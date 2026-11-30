// A panel menu lights exactly one item, as a native menu does: the item
// focused on opening (the current choice) must not stay lit once the
// pointer moves to another one.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { test } = require("node:test");

const ui = path.join(__dirname, "../ui");
const scripts = require("./panel_harness.cjs");

/// A select of `names` opened through the panel's menus, its first choice
/// current.
function menuWith(names) {
  const listeners = {};
  const document = { activeElement: null, body: { append() {} } };
  const items = names.map((name) => {
    const item = {
      name,
      value: name,
      closest: (selector) => (selector === "button" ? item : null),
      focus(options) { item.options = options; document.activeElement = item; },
    };
    return item;
  });
  const box = { width: 120, height: 80, right: 200, bottom: 20 };
  const menu = {
    style: {},
    children: items,
    set innerHTML(_) {},
    setAttribute() {},
    addEventListener: (type, handler) => { listeners[type] = handler; },
    getBoundingClientRect: () => box,
  };
  document.createElement = () => menu;
  const trigger = {
    value: names[0],
    dataset: { options: JSON.stringify(names.map((name) => [name, name])) },
    getAttribute: () => "Range",
    setAttribute() {},
    getBoundingClientRect: () => box,
  };
  const microtasks = [];
  const context = scripts.load(scripts.sandbox({ queueMicrotask: (fn) => microtasks.push(fn) }), "panel_format.js", "menus.js");
  const rerendered = [];
  const menus = context.createMenus({ document, window: { innerWidth: 300, innerHeight: 400 }, rerender: () => rerendered.push(true) });
  Object.assign(menu, { remove() {} });
  Object.assign(trigger, { removeAttribute() {}, isConnected: false });
  menus.showSelect(trigger);
  return { document, items, menus, microtasks, rerendered, move: (target) => listeners.pointermove({ target }) };
}

test("the item under the pointer takes focus from the current choice", () => {
  const m = menuWith(["30 minutes", "6 hours", "1 day"]);
  m.items[0].focus();
  m.move(m.items[2]);
  assert.equal(m.document.activeElement, m.items[2]);
  assert.equal(JSON.stringify(m.items[2].options), JSON.stringify({ preventScroll: true }));
});

test("moving over a separator or heading leaves focus where it is", () => {
  const m = menuWith(["Copy", "Open"]);
  m.items[1].focus();
  m.move({ closest: () => null });
  assert.equal(m.document.activeElement, m.items[1]);
});

test("a render held back while a menu is open runs once it closes", () => {
  const m = menuWith(["30 minutes", "6 hours"]);
  assert.equal(m.menus.holdRender(), true);
  assert.equal(m.menus.holdRender(), true);
  m.menus.close();
  assert.equal(m.menus.current(), null);
  // One redraw for every render held back, after the menu is gone.
  assert.equal(m.microtasks.length, 1);
  m.microtasks.shift()();
  assert.equal(m.rerendered.length, 1);
  assert.equal(m.menus.holdRender(), false);
  m.menus.close();
  assert.equal(m.microtasks.length, 0);
});

test("hover alone does not light an item; focus does", () => {
  const css = fs.readFileSync(path.join(ui, "style.css"), "utf8");
  assert.doesNotMatch(css, /\.select-menu button:hover/);
  assert.match(css, /\.select-menu button:focus \{[^}]*background: var\(--accent\)/);
});

test("a select menu as wide as its trigger stays right-aligned under it", () => {
  const document = { activeElement: null, body: { append() {} } };
  const item = { value: "30", focus() {}, closest: () => null };
  const menu = {
    style: {}, children: [item], set innerHTML(_) {}, setAttribute() {}, addEventListener() {},
    // Its options are 60px wide; a minimum width widens it.
    getBoundingClientRect: () => ({ width: Math.max(60, parseFloat(menu.style.minWidth) || 0), height: 40 }),
  };
  document.createElement = () => menu;
  const trigger = {
    value: "30", dataset: { options: JSON.stringify([["30", "30 minutes"]]) },
    getAttribute: () => "Range", setAttribute() {},
    getBoundingClientRect: () => ({ width: 150, right: 200, bottom: 20 }),
  };
  const context = scripts.load(scripts.sandbox(), "panel_format.js", "menus.js");
  context.createMenus({ document, window: { innerWidth: 300, innerHeight: 400 }, rerender() {} }).showSelect(trigger);
  assert.equal(menu.style.left, "50px");
});

/// An action menu of `items` opened through the panel's menus, with the
/// handler its clicks reach and the rerenders it ran.
function actionMenu(items) {
  const listeners = {};
  const attrs = {};
  const document = { activeElement: null, body: { append() {} } };
  const menu = {
    style: {},
    set innerHTML(_) {},
    querySelectorAll: () => [],
    setAttribute: (name, value) => { attrs[name] = value; },
    getAttribute: (name) => attrs[name] ?? null,
    addEventListener: (type, handler) => { listeners[type] = handler; },
    getBoundingClientRect: () => ({ width: 120, height: 80 }),
    remove() {},
  };
  document.createElement = () => menu;
  const trigger = (name) => ({
    name,
    dataset: { menu: JSON.stringify(items) },
    getAttribute: () => "Review",
    setAttribute() {},
    removeAttribute() {},
    getBoundingClientRect: () => ({ width: 20, right: 200, bottom: 20 }),
    focus() { document.activeElement = this; },
    isConnected: true,
  });
  const microtasks = [];
  const context = scripts.load(scripts.sandbox({ queueMicrotask: (fn) => microtasks.push(fn) }), "panel_format.js", "menus.js");
  const rerendered = [];
  const menus = context.createMenus({ document, window: { innerWidth: 300, innerHeight: 400 }, rerender: () => rerendered.push(true) });
  const first = trigger("first");
  menus.showMenu(first);
  /// Clicks an item; whether the click reaches the document's handler.
  const click = (keep) => {
    let reached = true;
    const item = { hasAttribute: (name) => name === "data-keep" && keep };
    listeners.click({ target: { closest: () => item }, stopPropagation: () => { reached = false; } });
    return reached;
  };
  return { attrs, document, first, menus, microtasks, rerendered, click, trigger };
}

test("a kept choice leaves its menu open and busy, and blocks another", () => {
  const m = actionMenu([{ label: "main", action: "traffic-assign", keep: true }]);
  assert.equal(m.click(true), true);
  assert.equal(m.menus.current()?.trigger, m.first);
  assert.equal(m.attrs["aria-busy"], "true");
  assert.equal(m.click(true), false);
  assert.equal(m.menus.current()?.trigger, m.first);
});

test("reopen redraws at once and opens the menu on the redrawn trigger", () => {
  const m = actionMenu([{ label: "main", action: "traffic-assign", keep: true }]);
  m.click(true);
  m.menus.holdRender();
  const next = m.trigger("next");
  m.menus.reopen(() => [next, true]);
  assert.equal(m.rerendered.length, 1);
  assert.equal(m.microtasks.length, 0);
  assert.equal(m.menus.current()?.trigger, next);
});

test("reopen with nothing left to review only focuses the trigger", () => {
  const m = actionMenu([{ label: "main", action: "traffic-assign", keep: true }]);
  m.click(true);
  const next = m.trigger("next");
  m.menus.reopen(() => [next, false]);
  assert.equal(m.menus.current(), null);
  assert.equal(m.document.activeElement, next);
});

test("a menu closed while its choice ran is not reopened", () => {
  const m = actionMenu([{ label: "main", action: "traffic-assign", keep: true }]);
  m.click(true);
  m.menus.close();
  m.menus.reopen(() => [m.trigger("next"), true]);
  assert.equal(m.menus.current(), null);
});

test("an ordinary choice closes its menu", () => {
  const m = actionMenu([{ label: "Copy", action: "copy" }]);
  assert.equal(m.click(false), true);
  assert.equal(m.menus.current(), null);
});
