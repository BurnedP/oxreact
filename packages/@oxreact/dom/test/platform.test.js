// SPDX-License-Identifier: MIT

import assert from "node:assert/strict";
import test from "node:test";
import { bootstrapDocument, installDOM, installInput, installPlatform } from "@oxreact/dom";
import { Journal } from "@oxreact/dom/journal";
import { menuEdit, nodeId } from "../dist/document.js";

function navigatorFor(host = {}) {
  const global = { Blob, File, reportError() {} };
  const document = bootstrapDocument(new Journal(), 1, 0, []);
  installPlatform(global, document, {
    utf8Encode: text => new TextEncoder().encode(text),
    utf8Decode: bytes => new TextDecoder().decode(bytes),
    postTask() {},
    ...host,
  });
  return global.navigator;
}

test("navigator identifies Linux x86_64 and aarch64", () => {
  for (const [arch, suffix] of [["x86_64", "x86_64"], ["aarch64", "aarch64"]]) {
    const navigator = navigatorFor({ os: "linux", arch });
    assert.equal(navigator.userAgent, `Mozilla/5.0 (X11; Linux ${suffix}) Oxreact`);
    assert.equal(navigator.platform, `Linux ${suffix}`);
  }
});

test("navigator identifies macOS and Windows independent of architecture", () => {
  const mac = navigatorFor({ os: "macos", arch: "aarch64" });
  assert.equal(mac.userAgent, "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Oxreact");
  assert.equal(mac.platform, "MacIntel");

  const windows = navigatorFor({ os: "windows", arch: "aarch64" });
  assert.equal(windows.userAgent, "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Oxreact");
  assert.equal(windows.platform, "Win32");
});

test("navigator reports online, as the worker navigator and Chromium do", () => {
  const navigator = navigatorFor();
  assert.equal("onLine" in navigator, true);
  assert.equal(navigator.onLine, true);
});

test("navigator defaults to Linux x86_64 when host identity is omitted", () => {
  const navigator = navigatorFor();
  assert.equal(navigator.userAgent, "Mozilla/5.0 (X11; Linux x86_64) Oxreact");
  assert.equal(navigator.platform, "Linux x86_64");
});

test("execCommand copies and cuts through the platform clipboard only during a user gesture", () => {
  const global = { Blob, File, reportError() {} };
  const document = bootstrapDocument(new Journal(), 1, 0, []);
  const body = document.appendChild(document.createElement("html")).appendChild(document.createElement("body"));
  const field = body.appendChild(document.createElement("textarea"));
  const writes = [];
  installPlatform(global, document, {
    utf8Encode: text => new TextEncoder().encode(text),
    utf8Decode: bytes => new TextDecoder().decode(bytes),
    postTask() {},
    clipboardRead() {},
    clipboardWrite(_request, data) {
      writes.push(data.map(([type, bytes]) => [type, new TextDecoder().decode(bytes)]));
    },
  });
  const dispatch = installInput(document, { inputResult() {} });
  const events = [];
  for (const type of ["copy", "cut"]) field.addEventListener(type, event => events.push([type, event.isTrusted]));

  assert.deepEqual(["copy", "Cut", "paste", "bold"].map(command => document.queryCommandSupported(command)),
    [true, true, false, false]);
  field.value = "hello world";
  field.focus();
  field.setSelectionRange(0, 5);
  assert.equal(document.queryCommandEnabled("copy"), false);
  assert.equal(document.execCommand("copy"), false, "no user gesture");
  assert.deepEqual(events, []);

  dispatch({ id: 1, type: "pointerdown", target: nodeId(field), related: 0, time: 1, cancelable: true, fields: {
    pointerType: "mouse", pointerId: 1, button: 0, buttons: 1, isPrimary: true, boundaryUpdate: false,
    x: 1, y: 1, pressure: 0.5, samples: [], clickCount: 1,
    ctrlKey: false, altKey: false, shiftKey: false, metaKey: false,
  } });
  field.setSelectionRange(0, 5);
  assert.equal(document.queryCommandEnabled("copy"), true);
  assert.equal(document.execCommand("copy"), true);
  assert.equal(document.execCommand("cut"), true);
  assert.equal(document.execCommand("paste"), false);
  assert.deepEqual(events, [["copy", true], ["cut", true]]);
  assert.deepEqual(writes, [[["text/plain", "hello"]], [["text/plain", "hello"]]]);
  assert.equal(field.value, " world");
});

// A DOM without the engine parses no markup, so the pages are built by hand.
const tree = (tag, attributes, ...children) => document => {
  const element = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes)) element.setAttribute(name, value);
  element.append(...children.map(child => typeof child === "string" ? child : child(document)));
  return element;
};

function selectionPage(markup) {
  const global = { Blob, File, reportError(error) { throw error; } };
  const document = installDOM(global);
  const writes = [];
  installPlatform(global, document, {
    utf8Encode: text => new TextEncoder().encode(text),
    utf8Decode: bytes => new TextDecoder().decode(bytes),
    postTask() {},
    clipboardRead() {},
    clipboardWrite(_request, data) {
      writes.push(Object.fromEntries(data.map(([type, bytes]) => [type, new TextDecoder().decode(bytes)])));
    },
  });
  document.body.append(markup(document));
  const events = [];
  for (const type of ["copy", "cut", "beforeinput", "input"]) {
    document.addEventListener(type, event => events.push([type, event.target.id, event.inputType ?? ""]), true);
  }
  const run = (key, time = 1) => menuEdit(document, key, time, document.activeElement);
  return { document, writes, events, run, byId: id => document.getElementById(id), selection: document.getSelection() };
}

test("copying a document selection writes its text and markup", () => {
  const { writes, events, run, byId, selection } = selectionPage(tree("p", { id: "p" }, "Hello ", tree("b", { id: "b" }, "bold & more")));
  run("copy");
  assert.deepEqual(writes, [], "nothing is selected");
  selection.setBaseAndExtent(byId("p").firstChild, 2, byId("b").firstChild, 6);
  run("copy");
  assert.equal(writes[0]["text/plain"], "llo bold &");
  assert.match(writes[0]["text/html"], /llo .*<b [^>]*>bold &amp;<\/b>/);
  run("cut");
  assert.equal(writes.length, 1, "a cut outside an editing host takes nothing");
  assert.equal(byId("p").textContent, "Hello bold & more");
  assert.deepEqual(events.map(event => event.slice(0, 2)), [["copy", ""], ["copy", "p"], ["cut", "p"]]);
});

test("a copy listener that prevents the default supplies the clipboard", () => {
  const { document, writes, run, byId, selection } = selectionPage(tree("p", { id: "p" }, "Hello"));
  selection.selectAllChildren(byId("p"));
  document.addEventListener("copy", event => {
    event.preventDefault();
    event.clipboardData.setData("text/plain", "mine");
  });
  run("copy");
  assert.deepEqual(writes, [{ "text/plain": "mine" }]);
});

test("cutting in an editing host removes the selection", () => {
  const cut = (children, from, to) => {
    const page = selectionPage(tree("div", { id: "e", contenteditable: "" }, ...children));
    const host = page.byId("e");
    const point = ([path, offset]) => [path.reduce((node, index) => node.childNodes[index], host), offset];
    page.selection.setBaseAndExtent(...point(from), ...point(to));
    page.run("cut");
    return { ...page, html: host.innerHTML, host };
  };
  const page = cut(["one two three"], [[0], 4], [[0], 7]);
  assert.equal(page.writes[0]["text/plain"], "two");
  assert.equal(page.html, "one&nbsp; three");
  assert.deepEqual(page.events, [["cut", "e", ""], ["beforeinput", "e", "deleteByCut"], ["input", "e", "deleteByCut"]]);
  assert.equal(page.selection.anchorOffset, 4);
  assert.equal(cut(["one two"], [[0], 0], [[0], 3]).html, "&nbsp;two");
  assert.equal(cut(["one two"], [[0], 4], [[0], 7]).html, "one&nbsp;");
  assert.equal(cut(["a ", tree("b", {}, "two"), " c"], [[1, 0], 0], [[1, 0], 3]).html, "a &nbsp;c");
  assert.equal(cut(["one"], [[0], 0], [[0], 3]).html, "<br>");
  const joined = cut([tree("div", {}, "one"), tree("div", {}, "two ", tree("i", {}, "x"))], [[0, 0], 1], [[1, 0], 2]);
  assert.equal(joined.html, "<div>oo <i>x</i></div>");
  assert.equal(joined.selection.anchorNode.data, "oo ");
});

test("a prevented beforeinput keeps the cut text in place", () => {
  const { document, writes, run, byId, selection } = selectionPage(tree("div", { id: "e", contenteditable: "" }, "alpha"));
  selection.setBaseAndExtent(byId("e").firstChild, 1, byId("e").firstChild, 3);
  document.addEventListener("beforeinput", event => event.preventDefault());
  run("cut");
  assert.equal(writes[0]["text/plain"], "lp");
  assert.equal(byId("e").textContent, "alpha");
});

test("plain text goes to the Windows clipboard with CR LF line endings", async () => {
  for (const [os, lines] of [["windows", "a\r\nb\r\nc\r\nd"], ["linux", "a\nb\r\nc\rd"]]) {
    const global = { Blob, File, reportError(error) { throw error; } };
    const document = installDOM(global);
    const writes = [];
    const complete = installPlatform(global, document, {
      os,
      utf8Encode: value => new TextEncoder().encode(value),
      utf8Decode: bytes => new TextDecoder().decode(bytes),
      postTask() {},
      clipboardRead() {},
      clipboardWrite(request, data) {
        writes.push(Object.fromEntries(data.map(([type, bytes]) => [type, new TextDecoder().decode(bytes)])));
        queueMicrotask(() => complete(request, true));
      },
    });
    const value = "a\nb\r\nc\rd";
    await global.navigator.clipboard.writeText(value);
    assert.deepEqual(writes, [{ "text/plain": lines }], os);

    writes.length = 0;
    const field = document.body.appendChild(document.createElement("textarea"));
    field.value = "x\ny";
    field.focus();
    field.select();
    menuEdit(document, "copy", 1, field);
    document.addEventListener("copy", event => {
      event.preventDefault();
      event.clipboardData.setData("text/plain", "own\nlines");
    });
    menuEdit(document, "copy", 1, field);
    assert.deepEqual(writes.map(entry => entry["text/plain"]), [os === "windows" ? "x\r\ny" : "x\ny", "own\nlines"], os);
  }
});

test("pasting custom and structured types exposes string items while images stay files", async () => {
  const global = { Blob, File, reportError(error) { throw error; } };
  const document = installDOM(global);
  let clipboard = [];
  const complete = installPlatform(global, document, {
    utf8Encode: value => new TextEncoder().encode(value),
    utf8Decode: bytes => new TextDecoder().decode(bytes),
    postTask(callback) { queueMicrotask(callback); },
    clipboardRead(request) { queueMicrotask(() => complete(request, true, clipboard)); },
    clipboardWrite(request, data) {
      clipboard = data;
      queueMicrotask(() => complete(request, true));
    },
  });
  const target = document.body.appendChild(document.createElement("div"));
  target.setAttribute("tabindex", "0");
  target.focus();

  const payload = '{"version":1,"items":[1,2]}';
  document.addEventListener("copy", event => {
    event.preventDefault();
    event.clipboardData.setData("application/vnd.example+json", payload);
    event.clipboardData.setData("text/plain", "fallback");
    event.clipboardData.setData("text/html", "<b>hi</b>");
  }, { once: true });

  let pasted = null;
  document.addEventListener("paste", event => { pasted = event.clipboardData; });

  menuEdit(document, "copy", 1, target);
  menuEdit(document, "paste", 2, target);
  await new Promise(resolve => setTimeout(resolve));

  assert.ok(pasted);
  assert.deepEqual([...pasted.items].map(item => [item.kind, item.type]), [
    ["string", "application/vnd.example+json"],
    ["string", "text/plain"],
    ["string", "text/html"],
  ]);
  assert.deepEqual([...pasted.types], ["application/vnd.example+json", "text/plain", "text/html"]);
  assert.equal(pasted.files.length, 0);
  assert.equal(pasted.getData("application/vnd.example+json"), payload);
  assert.equal(pasted.getData("text/plain"), "fallback");
  assert.equal(pasted.getData("text/html"), "<b>hi</b>");
  assert.equal(pasted.items[0].getAsFile(), null);
  const asString = await new Promise(resolve => pasted.items[0].getAsString(resolve));
  assert.equal(asString, payload);

  const encode = text => new TextEncoder().encode(text);
  const pngBytes = Uint8Array.of(0x89, 0x50, 0x4e, 0x47);
  const webpBytes = Uint8Array.of(0x52, 0x49, 0x46, 0x46);
  clipboard = [
    ["text/plain", encode("plain")],
    ["text/html", encode("<i>rich</i>")],
    ["application/json", encode('{"ok":true}')],
    ["application/xhtml+xml", encode("<p/>")],
    ["Application/Vnd.Example+Json", encode('{"cased":1}')],
    ["application/x-custom", encode("opaque-text")],
    ["image/png", pngBytes],
    ["image/webp", webpBytes],
  ];
  pasted = null;
  menuEdit(document, "paste", 3, target);
  await new Promise(resolve => setTimeout(resolve));

  assert.ok(pasted);
  assert.deepEqual([...pasted.items].map(item => [item.kind, item.type]), [
    ["string", "text/plain"],
    ["string", "text/html"],
    ["string", "application/json"],
    ["string", "application/xhtml+xml"],
    ["string", "application/vnd.example+json"],
    ["string", "application/x-custom"],
    ["file", "image/png"],
    ["file", "image/webp"],
  ]);
  assert.deepEqual([...pasted.types], [
    "text/plain",
    "text/html",
    "application/json",
    "application/xhtml+xml",
    "application/vnd.example+json",
    "application/x-custom",
    "Files",
  ]);
  assert.equal(pasted.getData("text/plain"), "plain");
  assert.equal(pasted.getData("text/html"), "<i>rich</i>");
  assert.equal(pasted.getData("application/json"), '{"ok":true}');
  assert.equal(pasted.getData("application/xhtml+xml"), "<p/>");
  assert.equal(pasted.getData("application/vnd.example+json"), '{"cased":1}');
  assert.equal(pasted.getData("application/x-custom"), "opaque-text");
  assert.equal(pasted.getData("image/png"), "");
  assert.equal(pasted.files.length, 2);
  assert.equal(pasted.files[0].name, "image.png");
  assert.equal(pasted.files[0].type, "image/png");
  assert.equal(pasted.files[0].size, pngBytes.length);
  assert.equal(pasted.items[6].getAsFile(), pasted.files[0]);
  assert.equal(pasted.files[1].name, "clipboard");
  assert.equal(pasted.files[1].type, "image/webp");
  assert.equal(pasted.files[1].size, webpBytes.length);
  assert.equal(pasted.items[7].getAsFile(), pasted.files[1]);
});

test("pasting binary MIME families and invalid UTF-8 custom types stays File items with exact bytes", async () => {
  const global = { Blob, File, TextDecoder, reportError(error) { throw error; } };
  const document = installDOM(global);
  let clipboard = [];
  const complete = installPlatform(global, document, {
    utf8Encode: value => new TextEncoder().encode(value),
    utf8Decode: bytes => new TextDecoder().decode(bytes),
    postTask(callback) { queueMicrotask(callback); },
    clipboardRead(request) { queueMicrotask(() => complete(request, true, clipboard)); },
    clipboardWrite() {},
  });
  const target = document.body.appendChild(document.createElement("div"));
  target.setAttribute("tabindex", "0");
  target.focus();

  let pasted = null;
  document.addEventListener("paste", event => { pasted = event.clipboardData; });

  const encode = text => new TextEncoder().encode(text);
  const octetBytes = Uint8Array.of(0x00, 0xff, 0xfe, 0x80, 0x41);
  const pdfBytes = encode("%PDF-1.4\n1 0 obj\n<<>>\nendobj\n");
  const zipBytes = Uint8Array.of(0x50, 0x4b, 0x03, 0x04, 0xff);
  const audioBytes = Uint8Array.of(0x49, 0x44, 0x33, 0xff);
  const videoBytes = Uint8Array.of(0x00, 0x00, 0x00, 0x18, 0xff);
  const fontBytes = Uint8Array.of(0x77, 0x4f, 0x46, 0x32, 0xff);
  const invalidCustomBytes = Uint8Array.of(0xc3, 0x28, 0xff, 0x00);
  const validCustomText = "custom-utf8-✓";

  clipboard = [
    ["application/octet-stream", octetBytes],
    ["application/pdf", pdfBytes],
    ["application/zip", zipBytes],
    ["audio/mpeg", audioBytes],
    ["video/mp4", videoBytes],
    ["font/woff2", fontBytes],
    ["application/x-custom", invalidCustomBytes],
    ["application/x-custom-text", encode(validCustomText)],
    ["application/xml", encode("<root/>")],
    ["application/javascript", encode("export default 1;")],
  ];
  menuEdit(document, "paste", 1, target);
  await new Promise(resolve => setTimeout(resolve));

  assert.ok(pasted);
  assert.deepEqual([...pasted.items].map(item => [item.kind, item.type]), [
    ["file", "application/octet-stream"],
    ["file", "application/pdf"],
    ["file", "application/zip"],
    ["file", "audio/mpeg"],
    ["file", "video/mp4"],
    ["file", "font/woff2"],
    ["file", "application/x-custom"],
    ["string", "application/x-custom-text"],
    ["string", "application/xml"],
    ["string", "application/javascript"],
  ]);
  assert.deepEqual([...pasted.types], [
    "application/x-custom-text",
    "application/xml",
    "application/javascript",
    "Files",
  ]);
  assert.equal(pasted.getData("application/octet-stream"), "");
  assert.equal(pasted.getData("application/pdf"), "");
  assert.equal(pasted.getData("application/x-custom"), "");
  assert.equal(pasted.getData("application/x-custom-text"), validCustomText);
  assert.equal(pasted.getData("application/xml"), "<root/>");
  assert.equal(pasted.getData("application/javascript"), "export default 1;");

  assert.equal(pasted.files.length, 7);
  assert.deepEqual(new Uint8Array(await pasted.files[0].arrayBuffer()), octetBytes);
  assert.equal(pasted.files[0].name, "clipboard");
  assert.equal(pasted.files[0].type, "application/octet-stream");
  assert.deepEqual(new Uint8Array(await pasted.files[1].arrayBuffer()), pdfBytes);
  assert.equal(pasted.files[1].type, "application/pdf");
  assert.deepEqual(new Uint8Array(await pasted.files[6].arrayBuffer()), invalidCustomBytes);
  assert.equal(pasted.files[6].type, "application/x-custom");

  // Re-test valid UTF-8 on the same unknown type after a fatal decode error
  // to verify decoder reuse resets cleanly.
  clipboard = [["application/x-custom", encode(validCustomText)]];
  pasted = null;
  menuEdit(document, "paste", 2, target);
  await new Promise(resolve => setTimeout(resolve));

  assert.ok(pasted);
  assert.deepEqual([...pasted.items].map(item => [item.kind, item.type]), [
    ["string", "application/x-custom"],
  ]);
  assert.equal(pasted.files.length, 0);
  assert.equal(pasted.getData("application/x-custom"), validCustomText);
});
