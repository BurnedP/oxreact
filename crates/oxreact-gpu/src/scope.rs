// SPDX-License-Identifier: MIT
//! Error scopes that turn a failed GPU allocation into a value.
//!
//! wgpu hands an error that no scope captures to its default handler, which
//! panics the calling thread (`wgpu error: Out of Memory`). A panic on the
//! render thread fails the window and exits the runtime with every window,
//! so work that allocates memory proportional to page content runs inside a
//! [`Scope`] and recovers from an out-of-memory failure.

use std::fmt;

/// A GPU allocation that failed because the device ran out of memory. The
/// work it belonged to was dropped; the device and the process are intact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutOfMemory(pub String);

impl fmt::Display for OutOfMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GPU out of memory: {}", self.0)
    }
}

impl std::error::Error for OutOfMemory {}

/// What a [`Scope`] captured. An out-of-memory error wins over validation
/// errors, which follow from using the resource that failed to allocate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    OutOfMemory(String),
    Validation(String),
}

impl Failure {
    fn classify(oom: Option<String>, validation: Option<String>) -> Option<Self> {
        oom.map(Self::OutOfMemory)
            .or_else(|| validation.map(Self::Validation))
    }

    pub(crate) fn into_error(self) -> crate::Error {
        match self {
            Self::OutOfMemory(message) => Box::new(OutOfMemory(message)),
            Self::Validation(message) => format!("GPU validation error: {message}").into(),
        }
    }
}

/// Captures out-of-memory and validation errors raised on this thread until
/// [`Scope::pop`]. Internal errors keep wgpu's default handling.
pub(crate) struct Scope {
    validation: wgpu::ErrorScopeGuard,
    oom: wgpu::ErrorScopeGuard,
}

impl Scope {
    pub(crate) fn push(device: &wgpu::Device) -> Self {
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        Self { validation, oom }
    }

    /// Ends the scope. Native wgpu resolves the error future immediately.
    pub(crate) fn pop(self) -> Option<Failure> {
        let Self { validation, oom } = self;
        let oom = pollster::block_on(oom.pop()).map(|error| error.to_string());
        let validation = pollster::block_on(validation.pop()).map(|error| error.to_string());
        Failure::classify(oom, validation)
    }
}

/// What follows one attempt at GPU work that may run out of memory. Every
/// recovering caller follows the same rule: give memory back and try once
/// more, then drop the work; never retry a validation error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// The attempt succeeded.
    Done,
    /// The first attempt ran out of memory: give memory back, then retry.
    Retry(String),
    /// The retry ran out of memory too: drop the work, keep the process.
    GiveUp(String),
    /// A validation error, which is a bug: report it as an error.
    Fail(Failure),
}

impl Next {
    pub(crate) fn after(failure: Option<Failure>, retried: bool) -> Self {
        match failure {
            None => Self::Done,
            Some(Failure::OutOfMemory(message)) if retried => Self::GiveUp(message),
            Some(Failure::OutOfMemory(message)) => Self::Retry(message),
            Some(failure) => Self::Fail(failure),
        }
    }
}

/// Runs `work` inside a [`Scope`].
pub(crate) fn scoped<T>(device: &wgpu::Device, work: impl FnOnce() -> T) -> (T, Option<Failure>) {
    let scope = Scope::push(device);
    let value = work();
    (value, scope.pop())
}

/// Whether `error` reports a device that ran out of memory.
pub fn is_out_of_memory(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is::<OutOfMemory>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_memory_wins_over_the_validation_errors_it_causes() {
        assert_eq!(Failure::classify(None, None), None);
        assert_eq!(
            Failure::classify(Some("oom".into()), Some("invalid texture".into())),
            Some(Failure::OutOfMemory("oom".into()))
        );
        assert_eq!(
            Failure::classify(None, Some("bad copy".into())),
            Some(Failure::Validation("bad copy".into()))
        );
    }

    #[test]
    fn out_of_memory_retries_once_then_gives_up_and_validation_never_retries() {
        let oom = || Some(Failure::OutOfMemory("Out of Memory".into()));
        assert_eq!(Next::after(None, false), Next::Done);
        assert_eq!(Next::after(None, true), Next::Done);
        assert_eq!(
            Next::after(oom(), false),
            Next::Retry("Out of Memory".into())
        );
        assert_eq!(
            Next::after(oom(), true),
            Next::GiveUp("Out of Memory".into())
        );
        let invalid = Failure::Validation("bad copy".into());
        assert_eq!(
            Next::after(Some(invalid.clone()), false),
            Next::Fail(invalid.clone())
        );
        assert_eq!(
            Next::after(Some(invalid.clone()), true),
            Next::Fail(invalid)
        );
    }

    #[test]
    fn only_out_of_memory_converts_to_the_recoverable_error() {
        let oom = Failure::OutOfMemory("Out of Memory".into()).into_error();
        assert!(is_out_of_memory(oom.as_ref()));
        assert_eq!(oom.to_string(), "GPU out of memory: Out of Memory");
        let validation = Failure::Validation("bad copy".into()).into_error();
        assert!(!is_out_of_memory(validation.as_ref()));
        assert_eq!(validation.to_string(), "GPU validation error: bad copy");
    }
}
