// Keeps someone's place through an action that lands on the page it was
// made from, such as Pause or Save alerts. A form that worked is answered
// with a full page load, which starts over at the top: the scroll, the
// opened rows and the focus are put back after it.
import { openRows, showRow } from "./groups.js";

const KEY = "uf_place";

document.addEventListener("htmx:beforeOnLoad", (event) => {
  const { requestConfig, xhr } = event.detail;
  const next = xhr.getResponseHeader("HX-Redirect");
  if (requestConfig?.verb !== "post" || !next || new URL(next, location.href).pathname !== location.pathname) {
    return;
  }
  const place = {
    path: location.pathname,
    scroll: window.scrollY,
    rows: openRows(),
    button: requestConfig.triggeringEvent?.submitter?.id,
    monitor: requestConfig.formData.get("id"),
  };
  try {
    sessionStorage.setItem(KEY, JSON.stringify(place));
  } catch {
    // Storage is blocked: the page opens at its top.
  }
});

function take() {
  try {
    const place = JSON.parse(sessionStorage.getItem(KEY));
    sessionStorage.removeItem(KEY);
    return place?.path === location.pathname ? place : null;
  } catch {
    return null;
  }
}

async function restore() {
  const place = take();
  if (!place) {
    return;
  }
  await Promise.all(place.rows.map((id) => showRow(id, true)));
  window.scrollTo({ top: place.scroll, behavior: "instant" });
  // What the action has to say, then the button that was pressed, or after
  // a bulk action the first monitor it was for.
  const target =
    document.querySelector("main .notice.success[tabindex]") ||
    (place.button && document.getElementById(place.button)) ||
    (place.monitor && document.querySelector('.select-box[value="' + CSS.escape(place.monitor) + '"]'));
  if (document.activeElement === document.body) {
    target?.focus({ preventScroll: true });
  }
}

restore();
