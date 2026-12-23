// Short messages in the corner: what the last form did, a monitor that went
// down or came back while the dashboard was open, or a copy that worked. The
// region is a live one, so a screen reader says them too.

const LINGER = 6000;
// Long enough to read what went wrong, or to follow a link.
const LINGER_LONG = 12000;

function region() {
  return document.getElementById("toasts");
}

function dismiss(toast) {
  toast.classList.add("is-leaving");
  setTimeout(() => toast.remove(), 220);
}

/** Shows `text`, with a status glyph and a link when given. */
export function toast(text, { status = "", href = "", linger = LINGER } = {}) {
  const words = document.createElement(href ? "a" : "span");
  words.textContent = text;
  if (href) {
    words.href = href;
  }
  show(words, status, linger);
}

function show(words, status, linger) {
  const box = region();
  if (!box) {
    return;
  }
  const item = document.createElement("div");
  item.className = "toast";
  if (status) {
    const dot = document.createElement("span");
    dot.className = "dot dot-" + status;
    dot.setAttribute("aria-hidden", "true");
    item.append(dot);
  }
  item.append(words);
  while (box.children.length > 2) {
    box.firstElementChild.remove();
  }
  box.append(item);
  // It stays while it is being read or reached with the keyboard.
  const leave = () => {
    if (item.matches(":hover, :focus-within")) {
      setTimeout(leave, 1500);
    } else {
      dismiss(item);
    }
  };
  setTimeout(leave, linger);
}

// The page a saved form leads to brings word of what it did (done.rs).
// Moved into the live region a moment later, it is said as well as shown.
function sayDone() {
  const done = document.getElementById("done");
  if (!done) {
    return;
  }
  done.remove();
  const words = document.createElement("span");
  words.append(...done.childNodes);
  setTimeout(() => show(words, "up", words.querySelector("a") ? LINGER_LONG : LINGER), 150);
}

sayDone();
document.addEventListener("htmx:load", sayDone);

// Coming back to a page the browser kept must not show old news.
window.addEventListener("pagehide", () => region()?.replaceChildren());

// A form or button that got no proper answer changes nothing on the page, so
// say so: htmx leaves the page as it is. Whether it was stored is not known.
// Background refreshes only try again.
function failed(words) {
  return (event) => {
    if (event.detail.requestConfig?.verb !== "get") {
      toast(words, { status: "down", linger: LINGER_LONG });
    }
  };
}

const unanswered = failed("No answer from the server. Check your connection, then try again.");
document.addEventListener("htmx:sendError", unanswered);
document.addEventListener("htmx:timeout", unanswered);
document.addEventListener("htmx:responseError", failed("That did not work: the server had a problem. Try again in a moment."));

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
      toast(down + (down === 1 ? " monitor went down" : " monitors went down"), { status: "down" });
    }
    if (up) {
      toast(up + (up === 1 ? " monitor is back up" : " monitors are back up"), { status: "up" });
    }
    return;
  }
  changed.forEach(({ id, status, name }) => {
    toast(name + (status === "down" ? " is down" : " is back up"), { status, href: "/monitors/" + id });
  });
});
