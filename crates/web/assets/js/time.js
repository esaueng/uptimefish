// Relative times: <time datetime="ISO" data-relative> shows "5 minutes
// ago" and keeps it current. The server renders the same words, so pages
// read right before this runs. With data-relative="ahead" the time is yet
// to come: "in 5 days".
//
// Absolute times: <time datetime="ISO" data-local> is written in UTC by the
// server and rewritten here in the reader's time zone, in the same shape
// and with the zone's name; the UTC time moves to its tooltip. With
// data-local="short", for lists, only the day and the clock are written, and
// the whole time is in the tooltip. A stretch of time,
// <time datetime="ISO" data-until="ISO">, likewise. Tooltips and
// labels that mention a time (check strips, hourly squares, search hits)
// are rewritten the same way, so a page never mixes two zones. data-local
// set to "clock" leaves the date out, for a row under its day's heading;
// lists of those ([data-days]) are split again at the reader's midnights.
//
// Times very near: <time datetime="ISO" data-soon> counts down, "in 40
// seconds", in the server's words again.

const MINUTE = 60;
const HOUR = 3600;
const DAY = 86400;

/** "just now", "a minute ago", "3 hours ago", "2 days ago". */
export function ago(seconds) {
  if (seconds < MINUTE) {
    return "just now";
  }
  // Rounded down, as lengths of time are.
  const unit = (value, size, one, many) => {
    const n = Math.floor(value / size);
    return n <= 1 ? one : n + " " + many;
  };
  if (seconds < HOUR) {
    return unit(seconds, MINUTE, "a minute ago", "minutes ago");
  }
  if (seconds < DAY) {
    return unit(seconds, HOUR, "an hour ago", "hours ago");
  }
  return unit(seconds, DAY, "a day ago", "days ago");
}

/** "any moment now", "in 40 seconds", "in a minute", "in 3 hours". */
export function soon(seconds) {
  if (seconds < 5) {
    return "any moment now";
  }
  if (seconds <= 55) {
    // In steps of five, so the count down stays calm.
    return "in " + Math.ceil(seconds / 5) * 5 + " seconds";
  }
  const unit = (size, one, many) => {
    const n = Math.round(seconds / size);
    return n <= 1 ? one : "in " + n + " " + many;
  };
  if (seconds < 45 * MINUTE) {
    return unit(MINUTE, "in a minute", "minutes");
  }
  if (seconds < 22 * HOUR) {
    return unit(HOUR, "in an hour", "hours");
  }
  return unit(DAY, "in a day", "days");
}

const plural = (n, one) => n + " " + one + (n === 1 ? "" : "s");

/** "under a minute", "40 minutes", "1 hour 20 minutes", "2 days 4 hours". */
export function lengthWords(minutes) {
  const two = (large, small, one) => (small === 0 ? large : large + " " + plural(small, one));
  if (minutes < 1) {
    return "under a minute";
  }
  if (minutes < 60) {
    return plural(minutes, "minute");
  }
  if (minutes < 1440) {
    return two(plural(Math.floor(minutes / 60), "hour"), minutes % 60, "minute");
  }
  return two(plural(Math.floor(minutes / 1440), "day"), Math.floor((minutes % 1440) / 60), "hour");
}

/** "in 40 minutes", "in 1 day 4 hours", "in 5 days"; "now" once it is due. */
export function ahead(seconds) {
  if (seconds <= 0) {
    return "now";
  }
  const minutes = Math.floor((seconds + 30) / 60);
  return "in " + lengthWords(minutes >= 2880 ? minutes - (minutes % 1440) : minutes);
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

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/** "14:05" today, "31 Jan 14:05" before, with the year in another year. */
export function shortLocal(date, now = new Date()) {
  if (date.toDateString() === now.toDateString()) {
    return clock(date);
  }
  const year = date.getFullYear() === now.getFullYear() ? "" : " " + date.getFullYear();
  return date.getDate() + " " + MONTHS[date.getMonth()] + year + " " + clock(date);
}

/**
 * "2026-01-31 14:05 to 15:30 GMT+1", with the end's date if it differs, and
 * the start's zone where the clocks change in between.
 */
export function localSpan(from, to) {
  const start = local(from);
  const end = local(to);
  const day = start.slice(0, start.indexOf(" "));
  const named = zone(from) === zone(to) ? start.slice(0, start.indexOf("\u00a0")) : start;
  return named + " to " + (end.startsWith(day) ? end.slice(day.length + 1) : end);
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
  root.querySelectorAll("time[data-local], time[data-until], time[title]").forEach((element) => {
    const date = new Date(element.getAttribute("datetime"));
    if (element.dataset.utc || isUtc(date)) {
      return;
    }
    if (element.dataset.local === "short") {
      element.dataset.utc = element.title;
      element.title = local(date);
      element.textContent = shortLocal(date);
    } else if (element.hasAttribute("data-local")) {
      element.dataset.utc = element.textContent;
      element.title = element.textContent;
      element.textContent = element.dataset.local === "clock" ? clock(date) + "\u00a0" + zone(date) : local(date);
    } else if (element.dataset.until) {
      element.dataset.utc = element.textContent;
      element.title = element.textContent;
      element.textContent = localSpan(date, new Date(element.dataset.until));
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
    // A refresh gives the focus back before this moves its row.
    const focused = list.contains(document.activeElement) ? document.activeElement : null;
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
    focused?.focus({ preventScroll: true });
  });
}

function countDown(root) {
  const now = Date.now();
  root.querySelectorAll("time[data-soon]").forEach((element) => {
    const at = Date.parse(element.getAttribute("datetime"));
    const words = Number.isNaN(at) ? element.textContent : soon((at - now) / 1000);
    if (element.textContent !== words) {
      element.textContent = words;
    }
  });
}

export function refresh(root = document) {
  splitDays(root);
  localize(root);
  countDown(root);
  const now = Date.now();
  root.querySelectorAll("time[data-relative]").forEach((element) => {
    const at = Date.parse(element.getAttribute("datetime"));
    if (!Number.isNaN(at)) {
      const past = (now - at) / 1000;
      element.textContent = element.dataset.relative === "ahead" ? ahead(-past) : ago(Math.max(0, past));
    }
  });
}

refresh();
setInterval(() => {
  refresh();
  // A list that says "ends in 5 minutes" is out of date once it has.
  const due = [...document.querySelectorAll('time[data-relative="ahead"]')].some((element) => Date.parse(element.getAttribute("datetime")) <= Date.now());
  if (due) {
    document.body.dispatchEvent(new CustomEvent("uf-refresh"));
  }
}, 30000);
setInterval(countDown, 5000, document);
document.addEventListener("htmx:load", (event) => refresh(event.detail.elt.parentNode || document));
