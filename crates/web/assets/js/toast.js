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
// Long enough to follow a link.
const SECONDS_WITH_LINK = 12;

// When each notice came.
const shownAt = new WeakMap();

function region() {
  return document.getElementById("toasts");
}

function dismiss(note) {
  if (note.contains(document.activeElement)) {
    // Never drop the keyboard back to the top of the page.
    const other = [...(note.parentNode?.querySelectorAll("button") ?? [])].find((button) => !note.contains(button));
    (other || document.getElementById("main"))?.focus({ preventScroll: true });
  }
  // It fades out (app.css), no longer the notice about anything.
  delete note.dataset.about;
  note.classList.add("is-leaving");
  setTimeout(() => note.remove(), 220);
}

/**
 * Shows `message`. `action` adds a button, { label, run }, or a link,
 * { label, href }. A notice takes the place of an earlier one `about` the
 * same thing, such as the last check of the same monitor.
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
  if (action?.href) {
    const link = document.createElement("a");
    link.className = "toast-action";
    link.href = action.href;
    link.textContent = action.label;
    note.append(link);
  } else if (action) {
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
  shownAt.set(note, Date.now());
  [...box.children].filter((other) => other.dataset.about === about).forEach((other) => other.remove());
  while (box.querySelectorAll(".toast:not(.is-leaving)").length >= MOST) {
    box.querySelector(".toast:not(.is-leaving)").remove();
  }
  box.append(note);
  if (kind === "bad") {
    return;
  }
  let timer;
  const wait = () => {
    clearTimeout(timer);
    timer = setTimeout(() => dismiss(note), (action?.href ? SECONDS_WITH_LINK : SECONDS) * 1000);
  };
  const hold = () => clearTimeout(timer);
  note.addEventListener("mouseenter", hold);
  note.addEventListener("focusin", hold);
  note.addEventListener("mouseleave", wait);
  note.addEventListener("focusout", wait);
  wait();
}

// A notice the last page's form left for this one: its kind, its words and,
// if it has one, a link's words and its path here.
function waiting() {
  const match = document.cookie.match(/(?:^|;\s*)uf_notice=(good|bad|info)\.([^;|]*)(?:\|([^;|]*)\|([^;|]*))?/);
  if (!match) {
    return;
  }
  document.cookie = COOKIE + "=; Path=/; Max-Age=0; SameSite=Lax" + (location.protocol === "https:" ? "; Secure" : "");
  try {
    const href = decodeURIComponent(match[4] ?? "");
    // Only ever to a page of this server.
    const link = /^\/(?![/\\])/.test(href) ? { label: decodeURIComponent(match[3]), href } : null;
    toast(decodeURIComponent(match[2]), match[1], link);
  } catch {
    // Not ours: nothing to say.
  }
}

// Put into the live region a moment after the page, it is said as well as
// shown.
setTimeout(waiting, 150);
document.addEventListener("htmx:afterSettle", (event) => {
  // Only for a whole new page. A menu or a count that loads while the
  // browser is on its way to the next page must not use up its notice.
  if (event.detail.target === document.body) {
    waiting();
  }
});

// What went wrong on the way to the server. Until it is reached again the
// page may show what is no longer so, which must not pass unseen here.
const SERVER = "server";

// What was sent and refused, or never got there, is said each time, and stays
// until something gets through: the refreshes in between know nothing of it.
const REFUSED = "refused";
const UNSENT = "unsent";

const about = (...subjects) => region()?.querySelectorAll(subjects.map((subject) => '[data-about="' + subject + '"]').join()) ?? [];

/** Says that the server was not reached, or could not answer. */
function lost(message = "Could not reach the server. What you see may be out of date.") {
  if (!about(SERVER, UNSENT).length) {
    toast(message, "bad", null, SERVER);
  }
}

/** Says that what was just sent got no answer. */
export function unsent() {
  about(SERVER, REFUSED).forEach(dismiss);
  toast("No answer from the server. Check your connection, then try again.", "bad", null, UNSENT);
}

/** Says that what was just sent was refused, in an answer with no words. */
export function refused(status) {
  let message = "That did not work. Reload the page and try again.";
  if (status === 413) {
    message = "That is too long to send. Shorten it, then try again.";
  } else if (status >= 500) {
    message = "That did not work: the server had a problem. Try again in a moment.";
  }
  about(UNSENT).forEach(dismiss);
  toast(message, "bad", null, REFUSED);
}

/** Takes that back: the server answered, and with `sent` did as asked. */
export function found(sent) {
  about(SERVER, ...(sent ? [REFUSED, UNSENT] : [])).forEach(dismiss);
}

const posted = (event) => event.detail.requestConfig?.verb !== "get";

document.addEventListener("htmx:beforeSwap", (event) => {
  // An error that is not a page of ours, such as a proxy's, must not take
  // the place of the page and what was typed into it.
  const { xhr } = event.detail;
  if (xhr.status >= 400 && !/^text\/html/.test(xhr.getResponseHeader("Content-Type") ?? "")) {
    event.detail.shouldSwap = false;
    event.detail.isError = true;
  }
  // First of all: others look at what will be swapped.
}, true);
document.addEventListener("htmx:sendError", (event) => {
  if (posted(event)) {
    unsent();
  } else {
    lost();
  }
});
document.addEventListener("htmx:responseError", (event) => {
  const { status } = event.detail.xhr;
  if (posted(event)) {
    refused(status);
  } else if (status >= 500) {
    lost("The server had a problem. What you see may be out of date.");
  }
});
document.addEventListener("htmx:afterRequest", (event) => {
  if (event.detail.successful) {
    found(posted(event));
  }
});

// Coming back to a page the browser kept must not show old news.
window.addEventListener("pagehide", () => region()?.replaceChildren());

// A monitor that went down, or came back, while the list was open.
function statuses() {
  return new Map(
    Array.from(document.querySelectorAll("#monitor-table [data-monitor]"), (row) => [
      row.dataset.monitor,
      { status: row.dataset.status, name: row.querySelector(".row-link")?.textContent ?? "" },
    ]),
  );
}

let before = null;

document.addEventListener("htmx:beforeSwap", (event) => {
  if (event.detail.target?.id === "monitor-table") {
    before = statuses();
  }
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id !== "monitor-table" || !before) {
    return;
  }
  const changed = [];
  statuses().forEach(({ status, name }, id) => {
    const old = before.get(id)?.status;
    if (old && old !== status && (status === "down" || (old === "down" && status === "up"))) {
      changed.push({ id, status, name });
    }
  });
  before = null;
  if (changed.length > 3) {
    const down = changed.filter((monitor) => monitor.status === "down").length;
    const up = changed.length - down;
    if (down) {
      toast(down + (down === 1 ? " monitor went down." : " monitors went down."), "bad", null, "down");
    }
    if (up) {
      toast(up + (up === 1 ? " monitor is back up." : " monitors are back up."), "good", null, "up");
    }
    return;
  }
  changed.forEach(({ id, status, name }) => {
    const about = "/monitors/" + id;
    // A check just asked for has said so itself.
    const said = region()?.querySelector('[data-about="' + about + '"]');
    if (!said || Date.now() - shownAt.get(said) > 5000) {
      toast(name + (status === "down" ? " is down." : " is back up."), status === "down" ? "bad" : "good", { label: "View", href: about }, about);
    }
  });
});
