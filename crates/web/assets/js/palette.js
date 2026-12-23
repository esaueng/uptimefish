// The command palette: Ctrl-K or Cmd-K (or "/" outside a text field), or
// the search box in the top bar, opens a modal <dialog>. Typing asks the
// server for matches (htmx, /fragments/search); arrow keys move through
// the results, Enter opens one and Escape closes the dialog.
//
// A form that comes back with errors replaces the page's body, dialog and
// all, so everything is looked up when it is needed and listened for on the
// document.
import { effective, set } from "./theme.js";

const dialog = () => document.getElementById("palette");
const input = () => document.getElementById("palette-q");
const results = () => document.getElementById("palette-results");

function options() {
  return Array.from(results().querySelectorAll('[role="option"]'));
}

function select(option) {
  options().forEach((other) => other.setAttribute("aria-selected", String(other === option)));
  if (option) {
    input().setAttribute("aria-activedescendant", option.id);
    // The first one brings its heading back into view with it.
    if (option === options()[0]) {
      results().scrollTop = 0;
    } else {
      option.scrollIntoView({ block: "nearest" });
    }
  } else {
    input().removeAttribute("aria-activedescendant");
  }
}

function move(step) {
  const all = options();
  if (!all.length) {
    return;
  }
  const at = all.findIndex((option) => option.getAttribute("aria-selected") === "true");
  select(all[(at + step + all.length) % all.length]);
}

/** How many results a search has, for screen readers. */
function say() {
  const n = options().length;
  const words = !input().value.trim() ? "" : n === 0 ? "Nothing matches" : n === 1 ? "1 result" : n + " results";
  const status = document.getElementById("palette-status");
  if (status.textContent !== words) {
    status.textContent = words;
  }
}

function open() {
  if (!dialog()) {
    return;
  }
  if (!dialog().open) {
    dialog().showModal();
    select(options()[0]);
  }
  input().focus();
  input().select();
}

function isTyping(target) {
  return target.closest("input, textarea, select, [contenteditable='true']");
}

function name() {
  const mac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
  document.querySelectorAll("[data-shortcut]").forEach((kbd) => {
    kbd.textContent = mac ? "⌘K" : "Ctrl K";
  });
}

document.addEventListener("keydown", (event) => {
  const combo = (event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k";
  if (combo || (event.key === "/" && !isTyping(event.target) && !document.querySelector("dialog[open]"))) {
    event.preventDefault();
    open();
    return;
  }
  // Anywhere in the dialog, as a click may have moved the focus.
  if (!dialog()?.contains(event.target)) {
    return;
  }
  if (event.key === "ArrowDown" || event.key === "ArrowUp") {
    event.preventDefault();
    input().focus();
    move(event.key === "ArrowDown" ? 1 : -1);
  } else if (event.key === "Enter") {
    event.preventDefault();
    results().querySelector('[aria-selected="true"]')?.click();
  }
});

document.addEventListener("click", (event) => {
  if (event.target.closest("[data-palette-open]")) {
    open();
  } else if (event.target === dialog()) {
    dialog().close(); // The backdrop.
  } else if (event.target.closest("[data-palette-theme]")) {
    dialog().close();
    set(effective() === "dark" ? "light" : "dark");
  } else if (event.target.closest("#palette-results a[href]") && !(event.ctrlKey || event.metaKey || event.shiftKey)) {
    // A group's link stays on the dashboard, so no new page closes this.
    dialog().close();
  }
});

document.addEventListener("mousemove", (event) => {
  const option = event.target instanceof Element ? event.target.closest('#palette-results [role="option"]') : null;
  if (option && option.getAttribute("aria-selected") !== "true") {
    options().forEach((other) => other.setAttribute("aria-selected", String(other === option)));
    input().setAttribute("aria-activedescendant", option.id);
  }
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id === "palette-results") {
    select(options()[0]);
    say();
  }
});

name();
document.addEventListener("htmx:load", name);
