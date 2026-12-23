// Shortcuts on longer forms: words to start an update with, a length that
// fills in a maintenance window's end, a filter over a long list of ticks
// and an address made from a title. Each only types into fields that can be
// filled in without it. Behaviour hangs off data attributes, so a form that
// comes back with errors needs setting up only where it shows something.

/* Updates: [data-fill="#id"] puts its words into that field. */

function fill(button) {
  const field = document.querySelector(button.dataset.fill);
  if (!field) {
    return;
  }
  const starters = [...document.querySelectorAll("[data-fill]")].map((other) => other.dataset.fillWith.trim());
  const typed = field.value.trim();
  // Trying another start replaces the last one; words of one's own stay.
  field.value = !typed || starters.includes(typed) ? button.dataset.fillWith : typed + "\n" + button.dataset.fillWith;
  field.focus();
  field.setSelectionRange(field.value.length, field.value.length);
}

/* Maintenance: [data-window] holds a start and an end, both in UTC. */

const MINUTE = 60000;

const read = (field) => Date.parse(field.value + "Z");
const write = (field, at) => {
  field.value = new Date(at).toISOString().slice(0, 16);
};

function inWords(minutes) {
  const parts = [
    [Math.floor(minutes / 1440), "day"],
    [Math.floor((minutes % 1440) / 60), "hour"],
    [Math.round(minutes % 60), "minute"],
  ];
  return parts
    .filter(([n]) => n)
    .map(([n, unit]) => n + " " + unit + (n === 1 ? "" : "s"))
    .join(" ");
}

// The same hours on the reader's own clock, for anyone not in UTC.
function here(starts, ends) {
  const from = new Date(starts);
  const to = new Date(ends);
  if (!from.getTimezoneOffset() && !to.getTimezoneOffset()) {
    return "";
  }
  const day = { weekday: "short", day: "numeric", month: "short" };
  const clock = { hour: "2-digit", minute: "2-digit", hourCycle: "h23" };
  const show = (date, options) => new Intl.DateTimeFormat("en-GB", options).format(date);
  const sameDay = show(from, day) === show(to, day);
  return (
    " For you that is " + show(from, { ...day, ...clock }) + " to " +
    show(to, sameDay ? { ...clock, timeZoneName: "short" } : { ...day, ...clock, timeZoneName: "short" }) + "."
  );
}

function windowParts(box) {
  return {
    starts: box.querySelector('[name="starts_at"]'),
    ends: box.querySelector('[name="ends_at"]'),
    lengths: [...box.querySelectorAll("[data-minutes]")],
  };
}

function describe(box) {
  const { starts, ends, lengths } = windowParts(box);
  const minutes = (read(ends) - read(starts)) / MINUTE;
  lengths.forEach((button) => {
    button.setAttribute("aria-pressed", String(Number(button.dataset.minutes) === minutes));
  });
  let words = "";
  if (minutes > 0) {
    words = "Lasts " + inWords(minutes) + "." + here(read(starts), read(ends));
  } else if (minutes <= 0 && !box.querySelector(".error")) {
    words = "The end needs to be after the start."; // Unless an error says so.
  }
  box.querySelector("[data-window-words]").textContent = words;
}

function windowChanged(field) {
  const box = field.closest("[data-window]");
  const { starts, ends, lengths } = windowParts(box);
  // While a length is chosen, moving the start moves the end with it.
  const chosen = lengths.find((button) => button.getAttribute("aria-pressed") === "true");
  if (field === starts && chosen && !Number.isNaN(read(starts))) {
    write(ends, read(starts) + chosen.dataset.minutes * MINUTE);
  }
  describe(box);
}

function setLength(button) {
  const box = button.closest("[data-window]");
  const { starts, ends } = windowParts(box);
  if (Number.isNaN(read(starts))) {
    write(starts, Date.now());
  }
  write(ends, read(starts) + button.dataset.minutes * MINUTE);
  describe(box);
}

function startNow(button) {
  const { starts } = windowParts(button.closest("[data-window]"));
  write(starts, Date.now());
  windowChanged(starts);
}

/* Lists of ticks: [data-ticks] holds rows marked [data-item]. */

const box = (item) => item.querySelector('input[type="checkbox"]');

function count(list) {
  const boxes = [...list.querySelectorAll("[data-item]")].map(box);
  list.querySelector("[data-ticked]").textContent = boxes.filter((tick) => tick.checked).length + " of " + boxes.length + " selected";
}

function find(field) {
  const list = field.closest("[data-ticks]");
  const words = field.value.trim().toLowerCase();
  let shown = 0;
  list.querySelectorAll("[data-item]").forEach((item) => {
    const name = item.querySelector("label")?.textContent ?? item.textContent;
    item.hidden = !name.toLowerCase().includes(words);
    shown += item.hidden ? 0 : 1;
  });
  list.querySelector("[data-none]").hidden = shown > 0;
}

// The ones the filter hides keep their ticks: nobody sees them change.
function tickAll(button) {
  const list = button.closest("[data-ticks]");
  list.querySelectorAll("[data-item]:not([hidden])").forEach((item) => {
    box(item).checked = button.dataset.tick === "all";
  });
  count(list);
}

/* Addresses: [data-slug-of="#id"] follows that field until it is edited. */

function slug(text) {
  return text
    .normalize("NFKD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .slice(0, 63)
    .replace(/^-+|-+$/g, "");
}

document.addEventListener("click", (event) => {
  const button = event.target instanceof Element ? event.target.closest("button") : null;
  if (!button) {
    return;
  }
  if (button.matches("[data-fill]")) {
    fill(button);
  } else if (button.matches("[data-minutes]")) {
    setLength(button);
  } else if (button.matches("[data-start-now]")) {
    startNow(button);
  } else if (button.matches("[data-tick]")) {
    tickAll(button);
  }
});

document.addEventListener("input", (event) => {
  const field = event.target;
  if (field.matches("[data-find]")) {
    find(field);
  } else if (field.closest("[data-ticks]") && field.type === "checkbox") {
    count(field.closest("[data-ticks]"));
  } else if (field.closest("[data-window]")) {
    windowChanged(field);
  } else if (field.matches("[data-slug-of]")) {
    field.removeAttribute("data-slug-of");
  } else if (field.id) {
    const address = document.querySelector('[data-slug-of="#' + CSS.escape(field.id) + '"]');
    if (address) {
      address.value = slug(field.value);
    }
  }
});

// Enter in the filter would send the form it sits in.
document.addEventListener("keydown", (event) => {
  if (event.key === "Enter" && event.target instanceof Element && event.target.matches("[data-find]")) {
    event.preventDefault();
  }
});

function setUp() {
  document.querySelectorAll("[data-window]").forEach(describe);
  document.querySelectorAll("[data-ticks]").forEach(count);
}

setUp();
document.addEventListener("htmx:load", setUp);

/* A status page's sections: adding or moving one sends the form and shows
   it again. Focus goes to the section that changed, not to the top. */
document.addEventListener("htmx:afterSettle", (event) => {
  const parameters = event.detail.requestConfig?.parameters;
  const op = parameters?.op ?? parameters?.get?.("op");
  const names = document.querySelectorAll(".section-list input");
  if (!op || !names.length) {
    return;
  }
  const [kind, n] = op.split(":");
  const at = { add: names.length, up: n - 1, down: Number(n) + 1, remove: Math.max(1, n - 1) }[kind];
  const field = names[Math.min(at, names.length) - 1];
  requestAnimationFrame(() => {
    field?.focus({ preventScroll: true });
    field?.scrollIntoView({ block: "nearest" });
    if (kind === "add") {
      field?.select();
    }
  });
});
