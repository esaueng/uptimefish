// Short messages in the corner: a monitor that went down or came back while
// the dashboard was open, or a copy that worked. The region is a live one,
// so a screen reader says them too.

const LINGER = 6000;

function region() {
  return document.getElementById("toasts");
}

function dismiss(toast) {
  toast.classList.add("is-leaving");
  setTimeout(() => toast.remove(), 220);
}

/** Shows `text`, with a status glyph and a link when given. */
export function toast(text, { status = "", href = "" } = {}) {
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
  const words = document.createElement(href ? "a" : "span");
  words.textContent = text;
  if (href) {
    words.href = href;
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
  setTimeout(leave, LINGER);
}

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
