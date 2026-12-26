// Buttons that do something and keep the page: check a monitor now, pause
// or resume it, or take that back.
//
//   <button type="button" data-act="/monitors/3/check">
//
// The button posts to its path, the server answers with a notice
// (src/notice.rs) that toast.js shows, and the parts of the page that show
// monitors refresh themselves on `uf-refresh`. A list may be refreshed, and
// its buttons replaced, while an answer is on its way, so what is running
// is remembered by path and marked again on whatever button has it.

import { found, refused, toast, unsent } from "./toast.js";

const running = new Set();

// Seconds after which to look again for what is still under way.
const AGAIN = [1, 3, 9];

function mark(root = document) {
  root.querySelectorAll("[data-act], [data-busy]").forEach((button) => {
    const busy = running.has(button.dataset.busy || button.dataset.act);
    // Not `disabled`, which would drop the focus.
    button.setAttribute("aria-disabled", String(busy));
    button.classList.toggle("is-busy", busy);
  });
}

/** Asks the page's monitors, and anything else that listens, to refresh. */
export function refresh() {
  document.body.dispatchEvent(new CustomEvent("uf-refresh"));
}

/**
 * Posts to `path` and shows the notice that comes back. `body` is optional
 * form data. `key` names it where one path does several things: the same
 * thing is not asked for twice at once, and buttons with that `data-busy`
 * show that it is under way. Resolves to true when the server did it.
 */
export async function act(path, body = null, key = path) {
  if (running.has(key)) {
    return false;
  }
  running.add(key);
  mark();
  // "/monitors/3": what was paused a moment ago need not be said any more
  // once it runs again.
  const about = path.replace(/\/[^/]*$/, "");
  // The answer's, once there is one.
  let status = 0;
  try {
    const response = await fetch(path, {
      method: "POST",
      headers: { "HX-Request": "true", "HX-Current-URL": location.href, Accept: "application/json" },
      body: body ? new URLSearchParams(body) : null,
    });
    status = response.status;
    const login = response.headers.get("HX-Redirect");
    if (login) {
      location.assign(login);
      return false;
    }
    const notice = await response.json();
    found(response.ok);
    const undo = notice.undo && { label: notice.undo.label, run: () => act(notice.undo.post) };
    toast(notice.message, notice.kind, undo, about);
    if (notice.kind === "info" || notice.checking) {
      AGAIN.forEach((seconds) => setTimeout(refresh, seconds * 1000));
    }
    return response.ok;
  } catch {
    // Without an answer nothing is refreshed: that would fail too.
    if (status) {
      refused(status);
    } else {
      unsent();
    }
    return false;
  } finally {
    running.delete(key);
    mark();
    if (status) {
      refresh();
    }
  }
}

document.addEventListener("click", (event) => {
  const button = event.target.closest("[data-act]");
  if (button) {
    event.preventDefault();
    act(button.dataset.act);
  }
});

// A form that saves one part of a page and keeps the rest as it is. Sent
// again while it is being saved, it is saved once more after, as it is then:
// what the page shows must be what was saved.
const again = new Set();
document.addEventListener("submit", async (event) => {
  const form = event.target;
  if (!form.matches("form[data-act-form]")) {
    return;
  }
  event.preventDefault();
  const path = form.getAttribute("action");
  if (running.has(path)) {
    again.add(path);
    return;
  }
  do {
    again.delete(path);
    await act(path, new FormData(form));
  } while (again.has(path));
});

// Once settled: until then htmx still puts back the server's own classes.
document.addEventListener("htmx:afterSettle", () => {
  if (running.size > 0) {
    mark();
  }
});
