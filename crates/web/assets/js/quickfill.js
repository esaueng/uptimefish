// Shortcuts on longer forms: words to start an update with, a length that
// fills in a maintenance window's end, a filter over a long list of ticks
// and an address made from a title. Each only types into fields that can be
// filled in without it. Behaviour hangs off data attributes, so a form that
// comes back with errors needs setting up only where it shows something.
import { zoneName } from "./time.js";

/* Updates: [data-starter="#id"] puts its data-words into that field. */

function fill(button) {
  const field = document.querySelector(button.dataset.starter);
  if (!field) {
    return;
  }
  const starters = [...document.querySelectorAll("[data-starter]")].map((other) => other.dataset.words.trim());
  const typed = field.value.trim();
  // Trying another start replaces the last one; words of one's own stay.
  field.value = !typed || starters.includes(typed) ? button.dataset.words : typed + "\n" + button.dataset.words;
  field.focus();
  field.setSelectionRange(field.value.length, field.value.length);
}

/* Maintenance: [data-window] holds a start and an end. The server writes and
   reads them in UTC. Here people see and type them in their own time, as
   everywhere else, and a hidden field of the same name carries the UTC. */

const MINUTE = 60000;

const pad = (n, digits = 2) => String(n).padStart(digits, "0");

// Each date is converted by itself: clocks change between some of them.
const asTyped = (date) =>
  pad(date.getFullYear(), 4) + "-" + pad(date.getMonth() + 1) + "-" + pad(date.getDate()) +
  "T" + pad(date.getHours()) + ":" + pad(date.getMinutes());

const utcOf = (field) => field.parentElement.querySelector('input[type="hidden"]');
const read = (field) => Date.parse(utcOf(field).value + "Z");

function carry(field, at) {
  utcOf(field).value = Number.isNaN(at) ? "" : new Date(at).toISOString().slice(0, 16);
}

function write(field, at) {
  carry(field, at);
  field.value = Number.isNaN(at) ? "" : asTyped(new Date(at));
}

function localFields(box) {
  const { starts, ends } = windowParts(box);
  [starts, ends].forEach((field) => {
    const utc = document.createElement("input");
    utc.type = "hidden";
    utc.name = field.name;
    utc.value = field.value;
    field.after(utc);
    field.removeAttribute("name");
    write(field, read(field));
  });
}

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

function windowParts(box) {
  const [starts, ends] = box.querySelectorAll('input[type="datetime-local"]');
  return { starts, ends, lengths: [...box.querySelectorAll("[data-minutes]")] };
}

// The zone at that date, as the lists name it.
function nameZone(field) {
  const at = read(field);
  const name = zoneName(new Date(Number.isNaN(at) ? Date.now() : at));
  const label = field.labels[0];
  label.textContent = label.textContent.replace(/\(.*\)/, name === "UTC" ? "(UTC)" : "(your time, " + name + ")");
}

// An hour that is skipped when the clocks go forward cannot be meant.
function skipped(field) {
  const meant = asTyped(new Date(field.value));
  return !field.value || meant === field.value
    ? ""
    : " The clocks go forward then, so " + field.value.slice(11) + " becomes " + meant.slice(11) + ".";
}

function describe(box) {
  const { starts, ends, lengths } = windowParts(box);
  const minutes = (read(ends) - read(starts)) / MINUTE;
  lengths.forEach((button) => {
    button.setAttribute("aria-pressed", String(Number(button.dataset.minutes) === minutes));
  });
  nameZone(starts);
  nameZone(ends);
  let words = "";
  if (box.querySelector(".error")) {
    words = minutes > 0 ? "Lasts " + inWords(minutes) + "." : ""; // The error says what is wrong.
  } else if (minutes <= 0) {
    words = "The end needs to be after the start.";
  } else if (read(ends) <= Date.now()) {
    words = "This has already ended.";
  } else if (minutes > 0) {
    words = "Lasts " + inWords(minutes) + ".";
  }
  box.querySelector("[data-window-words]").textContent = words + skipped(starts) + skipped(ends);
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

/* Addresses: [data-slug-from="#id"] follows that field until it is edited.
   While it does it has data-slug-of, which a form shown again finds out from
   the address: one that is not what the title makes was typed. */

function slug(text) {
  return text
    .normalize("NFKD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .slice(0, 63)
    .replace(/^-+|-+$/g, "");
}

function followTitle(address) {
  const title = document.querySelector(address.dataset.slugFrom);
  if (!address.value || address.value === slug(title.value)) {
    address.dataset.slugOf = address.dataset.slugFrom;
  }
}

document.addEventListener("click", (event) => {
  const button = event.target instanceof Element ? event.target.closest("button") : null;
  if (!button) {
    return;
  }
  if (button.matches("[data-starter]")) {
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
    carry(field, new Date(field.value).getTime());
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
  document.querySelectorAll("[data-window]").forEach((box) => {
    if (windowParts(box).starts.name) {
      localFields(box); // Just sent, so still in UTC.
    }
    describe(box);
  });
  document.querySelectorAll("[data-slug-from]").forEach(followTitle);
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
