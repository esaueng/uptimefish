// The command palette: Ctrl-K or Cmd-K (or "/" outside a text field), or
// the search box in the top bar, opens a modal <dialog>. Typing asks the
// server for matches (htmx, /fragments/search); arrow keys move through
// the results, Enter opens one and Escape closes the dialog.

const dialog = document.getElementById("palette");
const input = document.getElementById("palette-q");
const results = document.getElementById("palette-results");

function options() {
  // Options the look hides (such as "Feed the fish" in plain) are skipped.
  return Array.from(results.querySelectorAll('[role="option"]')).filter((option) => option.getClientRects().length > 0);
}

function select(option) {
  options().forEach((other) => other.setAttribute("aria-selected", String(other === option)));
  if (option) {
    input.setAttribute("aria-activedescendant", option.id);
    option.scrollIntoView({ block: "nearest" });
  } else {
    input.removeAttribute("aria-activedescendant");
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

function open() {
  if (dialog.open) {
    input.select();
    return;
  }
  dialog.showModal();
  input.focus();
  input.select();
  select(options()[0]);
}

function isTyping(target) {
  return target.closest("input, textarea, select, [contenteditable='true']");
}

if (dialog && input && results) {
  const mac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
  document.querySelectorAll("[data-shortcut]").forEach((kbd) => {
    kbd.textContent = mac ? "⌘K" : "Ctrl K";
  });

  document.addEventListener("keydown", (event) => {
    const combo = (event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k";
    if (combo || (event.key === "/" && !isTyping(event.target) && !dialog.open)) {
      event.preventDefault();
      open();
    }
  });

  document.addEventListener("click", (event) => {
    if (event.target.closest("[data-palette-open]")) {
      open();
    }
  });

  // A click on the backdrop closes the dialog.
  dialog.addEventListener("click", (event) => {
    if (event.target === dialog) {
      dialog.close();
    }
  });

  input.addEventListener("keydown", (event) => {
    if (event.key === "ArrowDown") {
      event.preventDefault();
      move(1);
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      move(-1);
    } else if (event.key === "Enter") {
      const chosen = results.querySelector('[aria-selected="true"]');
      if (chosen) {
        event.preventDefault();
        chosen.click();
      }
    }
  });

  results.addEventListener("mousemove", (event) => {
    const option = event.target.closest('[role="option"]');
    if (option && option.getAttribute("aria-selected") !== "true") {
      select(option);
    }
  });

  document.body.addEventListener("htmx:afterSwap", (event) => {
    if (event.detail.target === results) {
      select(options()[0]);
    }
  });
}
