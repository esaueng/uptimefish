// Quick search: Ctrl-K or Cmd-K, or the search box in the top bar (which
// "/" presses on a page without a search box of its own, see shortcuts.js),
// opens a modal <dialog>. Typing asks the server for what matches (htmx,
// /fragments/search); arrow keys move through the list, Enter chooses an
// entry and Escape closes the dialog. Focus stays in the field, which names
// the current entry with aria-activedescendant.
//
// An entry is a link, a button that posts (`data-act`, which actions.js
// does) or a button that presses another control of the page (`data-press`).
// A form that comes back with errors replaces the whole page, so elements
// are looked up when used.

const dialog = () => document.getElementById("palette");
const input = () => document.getElementById("palette-q");
const results = () => document.getElementById("palette-results");

// The search the list answers, and whether Enter was pressed before its
// answer came.
let answered = "";
let chooseNext = false;
// The entry that was current before the list was replaced, and where the
// pointer was last.
let kept = "";
let pointer = "";

function options() {
  return Array.from(results().querySelectorAll('[role="option"]'));
}

function current() {
  return results().querySelector('[role="option"][aria-selected="true"]');
}

function select(option) {
  options().forEach((other) => other.setAttribute("aria-selected", String(other === option)));
  if (option) {
    input().setAttribute("aria-activedescendant", option.id);
    option.scrollIntoView({ block: "nearest" });
  } else {
    input().removeAttribute("aria-activedescendant");
  }
}

function first() {
  select(options()[0]);
  // With the heading above it.
  results().scrollTop = 0;
}

function move(step) {
  const all = options();
  if (!all.length) {
    return;
  }
  const at = all.indexOf(current());
  const next = at < 0 && step < 0 ? all.length - 1 : (at + step + all.length) % all.length;
  if (next === 0) {
    first();
  } else {
    select(all[next]);
  }
}

/** How many results a search has, for screen readers. */
function say() {
  const n = options().length;
  const words = !answered.trim() ? "" : n === 0 ? "Nothing matches" : n === 1 ? "1 result" : n + " results";
  const status = document.getElementById("palette-status");
  if (status.textContent !== words) {
    status.textContent = words;
  }
}

// Asks again at once, without waiting for a pause in the typing.
function ask() {
  input().dispatchEvent(new Event("search"));
}

function open() {
  const box = dialog();
  if (!box) {
    return;
  }
  const field = input();
  if (box.open) {
    field.select();
    return;
  }
  box.showModal();
  field.focus();
  field.select();
  first();
  if (field.value || answered) {
    // What it found may have changed since: a monitor paused, or down.
    ask();
  }
}

function choose(event, option) {
  if (option.href && (event.ctrlKey || event.metaKey || event.shiftKey)) {
    // A link for another tab: the list stays for the next one.
    return;
  }
  // First, as a notice shows on the page, and the entry may lead to a part
  // of this very page.
  dialog().close();
  if (option.dataset.press) {
    document.querySelector(option.dataset.press)?.click();
  }
}

document.addEventListener("click", (event) => {
  if (event.target.closest("[data-palette-open]")) {
    open();
    return;
  }
  const box = event.target.closest("#palette");
  const option = event.target.closest('#palette-results [role="option"]');
  if (option) {
    choose(event, option);
  } else if (box && event.target === box) {
    // The backdrop is the dialog itself.
    box.close();
  }
});

document.addEventListener("keydown", (event) => {
  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k") {
    event.preventDefault();
    open();
    return;
  }
  // Anywhere in the dialog, as a click may have moved the focus.
  if (event.isComposing || !dialog()?.contains(event.target)) {
    return;
  }
  if (event.key === "Escape") {
    // The browser would only empty the field, and close at the second press.
    event.preventDefault();
    dialog().close();
  } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
    event.preventDefault();
    input().focus();
    move(event.key === "ArrowDown" ? 1 : -1);
  } else if (event.key === "Enter") {
    event.preventDefault();
    if (input().value !== answered) {
      // The list is still that of an earlier search. Never choose from it:
      // an entry may pause a monitor.
      chooseNext = true;
      ask();
    } else {
      current()?.click();
    }
  }
});

function forget(event) {
  if (event.target === input() || event.target === dialog()) {
    chooseNext = false;
  }
}

document.addEventListener("input", forget);
// Closing does not bubble.
document.addEventListener("close", forget, true);

// Only a pointer that moves chooses. Browsers also send this when the list
// changes under one that rests, which must not take over from the keyboard.
document.addEventListener("mousemove", (event) => {
  const now = event.clientX + " " + event.clientY;
  const moved = now !== pointer;
  pointer = now;
  const option = moved && event.target.closest?.('#palette-results [role="option"]');
  if (option && option !== current()) {
    select(option);
  }
});

document.addEventListener("htmx:beforeSwap", (event) => {
  if (event.detail.target === results()) {
    kept = current()?.id ?? "";
  }
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target !== results()) {
    return;
  }
  const asked = event.detail.requestConfig?.parameters?.q ?? "";
  const same = asked === answered && kept && document.getElementById(kept);
  answered = asked;
  if (same) {
    select(same);
  } else {
    first();
  }
  say();
  if (chooseNext && asked === input().value) {
    chooseNext = false;
    const option = current();
    // Nobody has seen this list yet. What changes a monitor is done only if
    // no other one was meant; else it takes a second Enter.
    if (option && (!option.dataset.act || results().querySelectorAll("[data-act]").length === 1)) {
      option.click();
    }
  }
});

// The shortcut as this machine's keyboard has it.
function name() {
  if (/Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent)) {
    document.querySelectorAll("[data-shortcut]").forEach((kbd) => {
      kbd.textContent = "⌘K";
    });
  }
}

name();
document.addEventListener("htmx:afterSettle", (event) => {
  if (event.detail.target === document.body) {
    name();
    answered = "";
  }
});
