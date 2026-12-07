// Relative times: <time datetime="ISO" data-relative> shows "5 minutes
// ago" and keeps it current. The server renders the same words, so pages
// read right before this runs.

const MINUTE = 60;
const HOUR = 3600;
const DAY = 86400;

/** "just now", "a minute ago", "3 hours ago", "2 days ago". */
export function ago(seconds) {
  if (seconds < 45) {
    return "just now";
  }
  const unit = (value, size, one, many) => {
    const n = Math.round(value / size);
    return n <= 1 ? one : n + " " + many;
  };
  if (seconds < 45 * MINUTE) {
    return unit(seconds, MINUTE, "a minute ago", "minutes ago");
  }
  if (seconds < 22 * HOUR) {
    return unit(seconds, HOUR, "an hour ago", "hours ago");
  }
  return unit(seconds, DAY, "a day ago", "days ago");
}

export function refresh(root = document) {
  const now = Date.now();
  root.querySelectorAll("time[data-relative]").forEach((element) => {
    const at = Date.parse(element.getAttribute("datetime"));
    if (!Number.isNaN(at)) {
      element.textContent = ago(Math.max(0, (now - at) / 1000));
    }
  });
}

refresh();
setInterval(refresh, 30000);
document.addEventListener("htmx:load", (event) => refresh(event.detail.elt.parentNode || document));
