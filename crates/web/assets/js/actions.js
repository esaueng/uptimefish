// Small things a page is expected to do: copy a secret, show a password,
// open a table row wherever it is clicked. Each hangs off a data attribute,
// and the page works without any of them.
import { toast } from "./toasts.js";

async function write(text) {
  if (navigator.clipboard && window.isSecureContext) {
    await navigator.clipboard.writeText(text);
    return;
  }
  // A server reached over plain HTTP has no clipboard API.
  const area = document.createElement("textarea");
  area.value = text;
  area.readOnly = true;
  area.className = "visually-hidden";
  document.body.append(area);
  area.select();
  const copied = document.execCommand("copy");
  area.remove();
  if (!copied) {
    throw new Error("copy refused");
  }
}

// [data-copy="#id"] copies that element's text (or a field's value);
// data-copy with nothing in it copies the code before the button.
async function copy(button) {
  const source = button.dataset.copy ? document.querySelector(button.dataset.copy) : button.parentElement.querySelector("code, pre");
  if (!source) {
    return;
  }
  const words = button.querySelector("[data-copy-label]") ?? button;
  try {
    await write((source.value ?? source.textContent).trim());
    if (!button.dataset.was) {
      button.dataset.was = words.textContent;
      words.textContent = "Copied";
      setTimeout(() => {
        words.textContent = button.dataset.was;
        delete button.dataset.was;
      }, 1800);
    }
    button.focus({ preventScroll: true });
    toast("Copied to the clipboard", { status: "up" });
  } catch {
    // Leave it selected, ready for the keyboard shortcut.
    const range = document.createRange();
    range.selectNodeContents(source);
    getSelection().removeAllRanges();
    getSelection().addRange(range);
    toast("Press Ctrl+C or Cmd+C to copy");
  }
}

// [data-reveal] beside a password field shows and hides what is in it.
function reveal(button) {
  const field = button.parentElement.querySelector("input");
  if (!field) {
    return;
  }
  const show = field.type === "password";
  field.type = show ? "text" : "password";
  button.setAttribute("aria-pressed", String(show));
}

document.addEventListener("click", (event) => {
  const target = event.target;
  if (!(target instanceof Element)) {
    return;
  }
  const copier = target.closest("[data-copy]");
  if (copier) {
    copy(copier);
    return;
  }
  const eye = target.closest("[data-reveal]");
  if (eye) {
    reveal(eye);
    return;
  }
  // [data-row-link]: a click anywhere on the row follows its first link,
  // except on a control of its own or at the end of selecting text.
  const row = target.closest("[data-row-link]");
  if (!row || event.defaultPrevented || target.closest("a, button, input, select, label, summary, form")) {
    return;
  }
  if (!getSelection().isCollapsed) {
    return;
  }
  const link = row.querySelector("a[href]");
  link?.dispatchEvent(
    new MouseEvent("click", { bubbles: true, cancelable: true, ctrlKey: event.ctrlKey, metaKey: event.metaKey, shiftKey: event.shiftKey }),
  );
});

// A password is hidden again before it is sent, so the browser offers to
// save it, and never keeps it as a plain field's history.
document.addEventListener("submit", (event) => {
  event.target.querySelectorAll?.('[data-reveal][aria-pressed="true"]').forEach(reveal);
}, true);
