// Keyboard shortcuts. Any link or button can have one:
//
//   <a href="/incidents" data-key="g i">
//   <button type="button" data-act="…" data-key="c">
//
// A key, or two in a row, presses the first visible element that has it.
// "/" goes to the page's own search box, or to quick search without one, and
// "?" lists the shortcuts. None of them act while someone types, in a menu's
// or a dialog's way, or with Ctrl, Alt or Cmd held. They can be turned off in
// that list, as speech input can set off single keys (WCAG 2.1.4).

const OFF = "uf_shortcuts_off";
const PAUSE = 1200;

let first = "";
let timer;

let on = true;
try {
  on = localStorage.getItem(OFF) !== "1";
} catch {
  // Private windows may refuse storage; a choice then lasts for the page.
}

function help() {
  return document.getElementById("shortcuts");
}

function typing(target) {
  return target instanceof Element && target.closest("input, textarea, select, [contenteditable='true']");
}

function visible(element) {
  return element.getClientRects().length > 0;
}

function find(keys) {
  return [...document.querySelectorAll("[data-key]")].find((element) => element.dataset.key === keys && visible(element));
}

function search() {
  const field = [...document.querySelectorAll("[data-page-search]")].find(visible);
  if (field) {
    field.focus();
    field.select();
  } else {
    document.querySelector("[data-palette-open]")?.click();
  }
}

function press(key) {
  const keys = first ? first + " " + key : key;
  first = "";
  clearTimeout(timer);
  const target = find(keys) || find(key);
  if (target) {
    target.focus({ preventScroll: true });
    target.click();
    return true;
  }
  if ([...document.querySelectorAll("[data-key]")].some((element) => element.dataset.key.startsWith(key + " "))) {
    first = key;
    timer = setTimeout(() => {
      first = "";
    }, PAUSE);
    return true;
  }
  return false;
}

function show() {
  const dialog = help();
  if (dialog && !dialog.open) {
    const choice = dialog.querySelector("#shortcuts-on");
    if (choice) {
      choice.checked = on;
    }
    dialog.showModal();
  }
}

document.addEventListener("keydown", (event) => {
  if (event.defaultPrevented || event.ctrlKey || event.metaKey || event.altKey || event.isComposing || event.repeat) {
    return;
  }
  if (typing(event.target) || document.querySelector("dialog[open], details.menu[open], details.dropdown[open]") || !on) {
    return;
  }
  if (event.key === "/") {
    event.preventDefault();
    search();
  } else if (event.key === "?") {
    event.preventDefault();
    show();
  } else if (/^[a-z]$/.test(event.key) && press(event.key)) {
    event.preventDefault();
  }
});

document.addEventListener("click", (event) => {
  const opener = event.target.closest("[data-shortcuts-open]");
  if (opener) {
    // Its menu closes, and the dialog gives the focus back to what had it.
    const menu = opener.closest("details");
    if (menu) {
      menu.open = false;
      menu.querySelector("summary").focus();
    }
    show();
  } else if (event.target === help() || event.target.closest("[data-shortcuts-close]")) {
    // The backdrop is the dialog itself.
    help().close();
  }
});

document.addEventListener("change", (event) => {
  if (event.target.id !== "shortcuts-on") {
    return;
  }
  on = event.target.checked;
  try {
    if (on) {
      localStorage.removeItem(OFF);
    } else {
      localStorage.setItem(OFF, "1");
    }
  } catch {
    // As above.
  }
});
