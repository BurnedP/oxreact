// SPDX-License-Identifier: MIT

import {
  ClipboardEvent, ClipboardItem, DataTransfer, DataTransferItem, DataTransferItemList,
  clipboardEntries, pasteTransfer,
} from "./clipboard.js";
import {
  clipboardControl, clipboardSelection, editClipboardSelection, focusedElement, installPlatformActions,
} from "./document.js";
import type { Document, Element } from "./document.js";
import { cutSelection, documentClip, selectionMarkup } from "./editing/copy.js";
import { pasteIntoHost } from "./editing/paste.js";
import { documentSelection } from "./selection.js";
import { dispatchTrustedEvent, DOMException, EventTarget } from "./events.js";
import { FileList } from "./file-list.js";
import { installFullscreen } from "./fullscreen.js";
import { registerWindowRequests } from "./native.js";
import { registerUpdater } from "./updater.js";
import { DragEvent } from "./drag.js";
import { navigatorIdentity } from "./navigator-identity.js";
import type { HostArch, HostOS } from "./navigator-identity.js";
import { shared } from "./related-realms.js";
import type { DOMFile } from "./file-list.js";
import { blobBytes } from "./fetch.js";
import type { BodyInit, NetworkBlob } from "./fetch.js";

type Bytes = Uint8Array<ArrayBuffer>;
type ClipboardData = [mime: string, bytes: Bytes][];
type FileData = [name: string, mime: string, modified: number, bytes: Bytes][];
type Host = {
  os?: HostOS;
  arch?: HostArch;
  clipboardRead?(request: number): void;
  clipboardWrite?(request: number, data: ClipboardData): void;
  fileOpen?(request: number, accept: string[], multiple: boolean): void;
  fileSave?(request: number, url: string, suggestedName: string): void;
  openExternal?(request: number, url: string): void;
  fullscreen?(request: number, enter: boolean): void;
  windowOp?(request: number, op: string, value?: unknown): void;
  updaterCheck?(request: number, timeoutMs: number | null, headers: [string, string][]): void;
  updaterDownload?(request: number, handle: number): void;
  updaterInstall?(request: number, handle: number, relaunch: boolean): void;
  updaterClose?(request: number, handle: number): void;
  utf8Encode(text: string): Bytes;
  utf8Decode(bytes: Bytes): string;
  postTask(callback: () => void): void;
};
const navigatorToken = Symbol("Navigator constructor");

type FatalTextDecoder = { decode(input?: Uint8Array): string };
type TextDecoderCtor = new (label: string, options: { fatal: boolean; ignoreBOM?: boolean }) => FatalTextDecoder;

const BINARY_CLIPBOARD_PREFIXES = ["image/", "audio/", "video/", "font/"] as const;
const BINARY_CLIPBOARD_TYPES = new Set([
  "application/octet-stream",
  "application/pdf",
  "application/zip",
]);
const TEXT_CLIPBOARD_TYPES = new Set([
  "application/json",
  "application/xml",
  "application/javascript",
]);

function isBinaryClipboardType(essence: string): boolean {
  return BINARY_CLIPBOARD_PREFIXES.some(prefix => essence.startsWith(prefix))
    || BINARY_CLIPBOARD_TYPES.has(essence);
}

function isTextClipboardType(essence: string): boolean {
  return essence.startsWith("text/")
    || TEXT_CLIPBOARD_TYPES.has(essence)
    || essence.endsWith("+json")
    || essence.endsWith("+xml");
}

export class Navigator {
  readonly userAgent: string;
  readonly platform: string;
  readonly language = "en-US";
  readonly languages = Object.freeze([this.language]);
  readonly maxTouchPoints = 0;
  // As WorkerNavigator does. The host does not watch connectivity yet, so
  // no online or offline event fires.
  readonly onLine = true;
  constructor(token: symbol, clipboard: EventTarget, host: Pick<Host, "os" | "arch">) {
    if (token !== navigatorToken) throw new TypeError("Illegal constructor");
    const identity = navigatorIdentity(host.os, host.arch);
    this.userAgent = identity.userAgent;
    this.platform = identity.platform;
    Object.defineProperty(this, "clipboard", { enumerable: true, value: clipboard });
  }
}

export function installPlatform(global: Record<PropertyKey, unknown>, document: Document, host: Host) {
  const Blob = global.Blob as new (parts: BodyInit[], options: { type: string }) => NetworkBlob;
  const File = global.File as new (parts: BodyInit[], name: string, options: { type: string; lastModified?: number }) => DOMFile;
  const TextDecoder = (global.TextDecoder ?? (globalThis as Record<PropertyKey, unknown>).TextDecoder) as TextDecoderCtor | undefined;
  const report = global.reportError as (error: unknown) => void;
  let strictUtf8: FatalTextDecoder | undefined;
  function decodeUtf8Strict(bytes: Bytes): string | null {
    if (TextDecoder === undefined) return null;
    strictUtf8 ??= new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
    try {
      return strictUtf8.decode(bytes);
    } catch {
      return null;
    }
  }
  const pending = new Map<number, (ok: boolean, payload: unknown) => void>();
  let next = 0;
  function request<T>(send: (id: number) => void): Promise<T> {
    return new Promise<T>((resolve, reject) => {
      const id = ++next;
      if (id > 0xffffffff) throw new RangeError("Host request ID space exhausted");
      pending.set(id, (ok, payload) => {
        if (ok) resolve(payload as T);
        else {
          const [name, message] = payload as [string, string];
          reject(new DOMException(message, name));
        }
      });
      try { send(id); }
      catch (error) { pending.delete(id); reject(error); }
    });
  }
  const canRead = host.clipboardRead !== undefined;
  const canWrite = host.clipboardWrite !== undefined;
  function clipboardDenied<T>(): Promise<T> {
    return Promise.reject(new DOMException("Clipboard access is unavailable", "NotAllowedError"));
  }
  function read(): Promise<ClipboardData> {
    return canRead ? request(id => host.clipboardRead!(id)) : clipboardDenied();
  }
  function write(data: ClipboardData): Promise<void> {
    return canWrite ? request(id => host.clipboardWrite!(id, data)) : clipboardDenied();
  }
  // As Chromium on Windows does, plain text that the page copies or writes
  // ends its lines with CR LF. What a copy listener supplies goes as it is.
  const plainText = (text: string): Bytes =>
    host.utf8Encode(host.os === "windows" ? text.replace(/\r\n?|\n/g, "\r\n") : text);
  const illegal = Symbol("Clipboard constructor");
  class Clipboard extends EventTarget {
    constructor(token: symbol) {
      super();
      if (token !== illegal) throw new TypeError("Illegal constructor");
    }
    async readText(): Promise<string> {
      const data = await read();
      const text = data.find(([mime]) => mime === "text/plain");
      return text === undefined ? "" : host.utf8Decode(text[1]);
    }
    writeText(text: string): Promise<void> { return write([["text/plain", plainText(String(text))]]); }
    async read(): Promise<ClipboardItem[]> {
      const data = await read();
      if (data.length === 0) return [];
      return [new ClipboardItem(Object.fromEntries(data.map(([type, bytes]) => [type, new Blob([bytes], { type })])))];
    }
    async write(items: Iterable<ClipboardItem>): Promise<void> {
      const list = [...items];
      if (list.length === 0) return;
      if (list.length !== 1) throw new DOMException("The native clipboard accepts one item", "NotAllowedError");
      const [item] = list;
      if (!(item instanceof ClipboardItem)) throw new TypeError("Expected a ClipboardItem");
      const entries = await Promise.all(item.types.map(async type => {
        const bytes = blobBytes(await item.getType(type))!;
        return [type, type === "text/plain" ? plainText(host.utf8Decode(bytes)) : bytes] as ClipboardData[number];
      }));
      await write(entries);
    }
  }

  // A same-origin frame's realm has no clipboard bindings of its own; its
  // shortcuts use its window's, which sandboxed frames cannot reach.
  const windowClipboard = shared("platform.clipboard", (): { current?: { read: typeof read; write: typeof write } } => ({}));
  if (canRead && canWrite) windowClipboard.current ??= { read, write };
  const framed = global.parent !== undefined && global.parent !== global;
  const editing = canRead && canWrite ? { read, write } : framed ? windowClipboard.current : undefined;

  const clipboard = new Clipboard(illegal);
  Object.assign(global, {
    Navigator, Clipboard, ClipboardItem, ClipboardEvent, DataTransfer, DataTransferItem, DataTransferItemList, FileList, DragEvent,
  });
  Object.defineProperty(global, "navigator", { configurable: true, enumerable: true, value: new Navigator(navigatorToken, clipboard, host) });

  function fire(target: Element, kind: string, data: DataTransfer, time: number): boolean {
    return dispatchTrustedEvent(target, new ClipboardEvent(kind, {
      clipboardData: data, bubbles: true, composed: true, cancelable: true,
    }), time);
  }
  async function paste(time: number): Promise<void> {
    const entries = await editing!.read();
    const focused = focusedElement(document);
    if (focused === null || !focused.isConnected) return;
    const transfer = () => pasteTransfer(entries.map(([type, bytes]) => {
      const mime = type.toLowerCase();
      const essence = mime.split(";", 1)[0].trim();
      const file = () => new File([bytes], essence === "image/png" ? "image.png" : "clipboard", { type: mime });
      if (isBinaryClipboardType(essence)) return { type: mime, value: file() };
      if (isTextClipboardType(essence)) return { type: mime, value: host.utf8Decode(bytes) };
      const text = decodeUtf8Strict(bytes);
      return { type: mime, value: text ?? file() };
    }), host.postTask);
    // In an editing host the event goes to where the selection starts.
    const control = clipboardControl(document, focused);
    const clip = control ? null : documentClip(document);
    // The selection takes the event unless another element has the focus.
    const selected = clip !== null && (focused === document.body || focused === document.documentElement || focused.contains(clip.target));
    const target = selected ? clip.target : focused;
    const data = transfer();
    if (!fire(target, "paste", data, time)) return;
    const read = (type: string) => data.types.includes(type) ? data.getData(type) : null;
    if (control) {
      const text = read("text/plain");
      if (text !== null) editClipboardSelection(document, target, "insertFromPaste", text, time);
    } else if (selected) pasteIntoHost(target, read("text/plain"), read("text/html"), transfer, time);
  }
  function copyOrCut(focused: Element, kind: "copy" | "cut", time: number): void {
    // Outside a focused text control the document selection is copied, and
    // the event goes to where it starts.
    const owner = focused.ownerDocument;
    const control = clipboardControl(owner, focused);
    const clip = control ? null : documentClip(owner);
    const target = clip?.target ?? focused;
    const data = new DataTransfer();
    if (!fire(target, kind, data, time)) {
      const entries: ClipboardData = clipboardEntries(data).map(({ type, value }) =>
        [type, typeof value === "string" ? host.utf8Encode(value) : blobBytes(value)!]);
      if (entries.length !== 0) void editing!.write(entries).catch(report);
    } else if (control) {
      const selection = clipboardSelection(owner, target);
      if (selection === "") return;
      void editing!.write([["text/plain", plainText(selection)]]).catch(report);
      if (kind === "cut") editClipboardSelection(owner, target, "deleteByCut", null, time);
    } else {
      // A listener may have changed the selection. A cut takes only what it can remove.
      const selected = documentClip(owner);
      if (selected === null || kind === "cut" && selected.host === null) return;
      const text = documentSelection(owner).toString();
      if (text === "") return;
      void editing!.write([["text/plain", plainText(text)],
        ["text/html", host.utf8Encode(selectionMarkup(selected.range))]]).catch(report);
      if (kind === "cut") cutSelection({ ...selected, target }, time);
    }
  }

  installPlatformActions(document, {
    mac: host.os === "macos",
    windows: host.os === "windows",
    clipboard: editing === undefined ? undefined : (target, key, time) => {
      if (key === "c") copyOrCut(target, "copy", time);
      else if (key === "x") copyOrCut(target, "cut", time);
      else if (key === "v") void paste(time).catch(report);
    },
    open: host.fileOpen === undefined ? undefined : async (accept, multiple) => {
      const files = await request<FileData | null>(id => host.fileOpen!(id, accept, multiple));
      return files?.map(([name, type, lastModified, bytes]) => new File([bytes], name, { type, lastModified })) ?? null;
    },
    save: host.fileSave === undefined ? undefined : (url, name) => {
      void request(id => host.fileSave!(id, url, name)).catch(report);
    },
    openExternal: host.openExternal === undefined ? undefined : url => {
      void request(id => host.openExternal!(id, url)).catch(report);
    },
    report,
  });
  if (host.fullscreen !== undefined) {
    installFullscreen(document, {
      send: enter => request(id => host.fullscreen!(id, enter)),
      postTask: host.postTask,
    });
  }
  if (host.windowOp !== undefined) {
    registerWindowRequests(global, (op, value) => request(id => host.windowOp!(id, op, value)));
  }
  if (
    host.updaterCheck !== undefined &&
    host.updaterDownload !== undefined &&
    host.updaterInstall !== undefined &&
    host.updaterClose !== undefined
  ) {
    registerUpdater(
      global,
      request,
      {
        updaterCheck: host.updaterCheck,
        updaterDownload: host.updaterDownload,
        updaterInstall: host.updaterInstall,
        updaterClose: host.updaterClose,
      },
      report,
    );
  }
  return (id: number, ok: boolean, payload: unknown): void => {
    const resolve = pending.get(id);
    pending.delete(id);
    resolve?.(ok, payload);
  };
}
