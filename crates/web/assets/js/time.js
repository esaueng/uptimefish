// Relative times: <time datetime="ISO" data-relative> shows "5 minutes
// ago" and keeps it current. The server renders the same words, so pages
// read right before this runs.
//
// Absolute times: <time datetime="ISO" data-local> is written in UTC by the
// server and rewritten here in the reader's time zone, in the same shape
// and with the zone's name; the UTC time moves to its tooltip. Tooltips and
// labels that mention a time (check strips, hourly squares, search hits)
// are rewritten the same way, so a page never mixes two zones. data-local
// set to "clock" leaves the date out, for a row under its day's heading;
// lists of those ([data-days]) are split again at the reader's midnights.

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

const pad = (n) => String(n).padStart(2, "0");

const zones = new Intl.DateTimeFormat(undefined, { timeZoneName: "short" });

function zone(date) {
  return zones.formatToParts(date).find((part) => part.type === "timeZoneName")?.value || "";
}

function clock(date) {
  return pad(date.getHours()) + ":" + pad(date.getMinutes());
}

/** The reader's zone at `date`, as it is named beside every time: "GMT+1". */
export function zoneName(date) {
  return isUtc(date) ? "UTC" : zone(date);
}

/** "2026-01-31 14:05 GMT+1", in the reader's time zone. */
export function local(date) {
  const day = date.getFullYear() + "-" + pad(date.getMonth() + 1) + "-" + pad(date.getDate());
  return day + " " + clock(date) + "\u00a0" + zone(date);
}

// Already right for a reader in UTC, and for anything that is no date.
function isUtc(date) {
  return Number.isNaN(date.getTime()) || date.getTimezoneOffset() === 0;
}

/** Text with "2026-01-31 14:05 UTC" or "14:00–15:00 UTC" in it, localized. */
export function localText(text, now = new Date()) {
  return text
    .replace(/(\d{4}-\d\d-\d\d) (\d\d:\d\d)[ \u00a0]UTC/g, (found, day, time) => {
      const date = new Date(day + "T" + time + "Z");
      return isUtc(date) ? found : local(date);
    })
    .replace(/(\d\d):00–(\d\d:00|now) UTC/, (found, hour, end) => {
      // An hour of the last 24: today's, or yesterday's if yet to come.
      const start = new Date(now);
      start.setUTCHours(Number(hour), 0, 0, 0);
      if (start > now) {
        start.setTime(start.getTime() - DAY * 1000);
      }
      const until = end === "now" ? end : clock(new Date(start.getTime() + HOUR * 1000));
      return isUtc(start) ? found : clock(start) + "–" + until + " " + zone(start);
    });
}

function localize(root) {
  root.querySelectorAll("time[data-local], time[title]").forEach((element) => {
    const date = new Date(element.getAttribute("datetime"));
    if (element.dataset.utc || isUtc(date)) {
      return;
    }
    if (element.hasAttribute("data-local")) {
      element.dataset.utc = element.textContent;
      element.title = element.textContent;
      element.textContent = element.dataset.local === "clock" ? clock(date) + "\u00a0" + zone(date) : local(date);
    } else if (element.hasAttribute("data-relative")) {
      element.dataset.utc = element.title;
      element.title = local(date) + " (" + element.title + ")";
    } else {
      element.dataset.utc = element.title;
      element.title = localText(element.title);
    }
  });
  if (new Date().getTimezoneOffset() === 0) {
    return;
  }
  root.querySelectorAll(".strip title, .squares-24 li > span, .palette-list .meta").forEach((element) => {
    // Once only: some zones are named "UTC+1", which reads as UTC again.
    if (!element.dataset.utc && element.textContent.includes("UTC")) {
      element.dataset.utc = element.textContent;
      element.textContent = localText(element.textContent);
      if (element.parentElement.title) {
        element.parentElement.title = element.textContent;
      }
    }
  });
}

function dayWords(date) {
  const midnight = (at) => new Date(at.getFullYear(), at.getMonth(), at.getDate()).getTime();
  const now = new Date();
  const ago = Math.round((midnight(now) - midnight(date)) / (DAY * 1000));
  if (ago === 0 || ago === 1) {
    return ago ? "Yesterday" : "Today";
  }
  const part = (options) => new Intl.DateTimeFormat("en-GB", options).format(date);
  const year = date.getFullYear() === now.getFullYear() ? "" : " " + date.getFullYear();
  return part({ weekday: "long" }) + " " + date.getDate() + " " + part({ month: "long" }) + year;
}

// The server splits a list at midnight UTC. Elsewhere its rows are dealt
// out again: each day is a copy of the first one's frame.
function splitDays(root) {
  if (new Date().getTimezoneOffset() === 0) {
    return;
  }
  root.querySelectorAll("[data-days]:not([data-split])").forEach((list) => {
    list.dataset.split = "";
    const rows = [...list.querySelectorAll("[data-at]")];
    const frame = list.querySelector(".day").cloneNode(true);
    frame.querySelector("ul").replaceChildren();
    const days = new Map();
    rows.forEach((row) => {
      const words = dayWords(new Date(row.dataset.at));
      if (!days.has(words)) {
        const day = frame.cloneNode(true);
        day.querySelector(".day-name").textContent = words;
        days.set(words, day);
      }
      days.get(words).querySelector("ul").append(row);
    });
    list.replaceChildren(...days.values());
  });
}

export function refresh(root = document) {
  splitDays(root);
  localize(root);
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
