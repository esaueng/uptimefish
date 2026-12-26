// Notices in the corner of the page: what a button did, whether the check
// just run was up, and what went wrong. They go away by themselves, but not
// while someone is on them, and a bad one stays until it is closed.
//
// The words come from the server as text and are only ever set as text. The
// box is a live region that is on every page from the start, so screen
// readers announce what is put in it.

const COOKIE = "uf_notice";
const SECONDS = 6;
const MOST = 3;
const KINDS = ["good", "bad", "info"];

function region() {
  return document.getElementById("toasts");
}

function dismiss(note) {
  const box = note.parentNode;
  const focused = note.contains(document.activeElement);
  note.remove();
  if (focused) {
    // Never drop the keyboard back to the top of the page.
    (box?.querySelector("button") || document.getElementById("main"))?.focus({ preventScroll: true });
  }
}

/**
 * Shows `message`. `action` adds a button: { label, run }. A notice takes
 * the place of an earlier one `about` the same thing, such as the last
 * check of the same monitor.
 */
export function toast(message, kind = "info", action = null, about = message) {
  const box = region();
  if (!box || !message) {
    return;
  }
  const note = document.createElement("div");
  note.className = "toast toast-" + (KINDS.includes(kind) ? kind : "info");
  const words = document.createElement("p");
  words.textContent = message;
  note.append(words);
  if (action) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "toast-action";
    button.textContent = action.label;
    button.addEventListener("click", () => {
      dismiss(note);
      action.run();
    });
    note.append(button);
  }
  const close = document.createElement("button");
  close.type = "button";
  close.className = "toast-close";
  close.setAttribute("aria-label", "Dismiss");
  close.addEventListener("click", () => dismiss(note));
  note.append(close);
  note.dataset.about = about;
  [...box.children].filter((other) => other.dataset.about === about).forEach((other) => other.remove());
  while (box.children.length >= MOST) {
    box.firstElementChild.remove();
  }
  box.append(note);
  if (kind === "bad") {
    return;
  }
  let timer;
  const wait = () => {
    clearTimeout(timer);
    timer = setTimeout(() => dismiss(note), SECONDS * 1000);
  };
  const hold = () => clearTimeout(timer);
  note.addEventListener("mouseenter", hold);
  note.addEventListener("focusin", hold);
  note.addEventListener("mouseleave", wait);
  note.addEventListener("focusout", wait);
  wait();
}

// A notice the last page's form left for this one.
function waiting() {
  const match = document.cookie.match(/(?:^|;\s*)uf_notice=(good|bad|info)\.([^;]*)/);
  if (!match) {
    return;
  }
  document.cookie = COOKIE + "=; Path=/; Max-Age=0; SameSite=Lax" + (location.protocol === "https:" ? "; Secure" : "");
  try {
    toast(decodeURIComponent(match[2]), match[1]);
  } catch {
    // Not ours: nothing to say.
  }
}

waiting();
document.addEventListener("htmx:afterSettle", waiting);

// What went wrong on the way to the server. Until it is reached again the
// page may show what is no longer so, which must not pass unseen here.
const SERVER = "server";

/** Says that the server was not reached, or could not answer. */
export function lost(message = "Could not reach the server. What you see may be out of date.") {
  if (!region()?.querySelector('[data-about="' + SERVER + '"]')) {
    toast(message, "bad", null, SERVER);
  }
}

/** Takes that back. */
export function found() {
  region()?.querySelectorAll('[data-about="' + SERVER + '"]').forEach(dismiss);
}

document.addEventListener("htmx:sendError", () => lost());
document.addEventListener("htmx:responseError", (event) => {
  if (event.detail.xhr.status >= 500) {
    lost("The server had a problem. What you see may be out of date.");
  }
});
document.addEventListener("htmx:afterRequest", (event) => {
  if (event.detail.successful) {
    found();
  }
});
