// Shortcuts on longer forms: words to start an update with, a length that
// fills in a maintenance window's end and an address made from a title. Each
// only types into fields that can be filled in without it. Behaviour hangs
// off data attributes, so a form that comes back with errors needs setting up
// only where it shows something. Lists of boxes to tick are in settings.js.
import { ago, ahead, lengthWords, zoneName } from "./time.js";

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
const DAY = 1440 * MINUTE;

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

// An hour that is repeated when the clocks go back can be meant twice: the
// other time that is typed the same, or NaN on any other day.
function twin(field) {
  const at = read(field);
  const offset = (days) => new Date(at + days * DAY).getTimezoneOffset() * MINUTE;
  const back = offset(1) - offset(-1);
  const other = back > 0 ? [at + back, at - back].find((time) => asTyped(new Date(time)) === field.value) : NaN;
  return other ?? NaN;
}

const labelled = (field) => (field.id === "f-starts_at" ? "start" : "end");

// Says which of the two is chosen, beside a button for the other.
function repeated(box, field) {
  const button = box.querySelector('[data-twin="#' + field.id + '"]');
  const other = twin(field);
  button.hidden = Number.isNaN(other);
  if (button.hidden) {
    return "";
  }
  const [chosen, rest] = other > read(field) ? ["first", "second"] : ["second", "first"];
  const clock = field.value.slice(11);
  button.textContent = "Use the " + rest + " " + clock + " as the " + labelled(field);
  return " The clocks go back then, so " + clock + " comes twice: the " + labelled(field) + " is the " + chosen + ", " + zoneName(new Date(read(field))) + ".";
}

function useTwin(button) {
  const field = document.querySelector(button.dataset.twin);
  carry(field, twin(field));
  windowChanged(field);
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
  if (minutes > 0 && read(ends) > Date.now()) {
    const wait = (read(starts) - Date.now()) / 1000;
    words = (wait > 0 ? "Starts " + ahead(wait) : "Started " + ago(-wait)) + " and lasts " + lengthWords(minutes) + ".";
  } else if (!box.querySelector(".error") && !Number.isNaN(minutes)) {
    // The error, where there is one, says what is wrong.
    words = minutes > 0 ? "This has already ended." : "The end needs to be after the start.";
  }
  words += skipped(starts) + skipped(ends) + repeated(box, starts) + repeated(box, ends);
  const note = box.querySelector("[data-window-words]");
  // It is read out when it changes, so leave it alone when it has not.
  if (note.textContent !== words) {
    note.textContent = words;
  }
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

/* Addresses: [data-slug-from="#id"] follows that field until it is edited.
   While it does it has data-slug-of. The hidden field [data-slug-typed] is
   sent along, so a form shown again knows an address was typed, even one
   that is just what the title makes. */

const slugTyped = () => document.querySelector("[data-slug-typed]");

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
  if (!address.value || (!slugTyped()?.value && address.value === slug(title.value))) {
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
  } else if (button.matches("[data-twin]")) {
    useTwin(button);
  }
});

document.addEventListener("input", (event) => {
  const field = event.target;
  if (field.closest("[data-window]")) {
    carry(field, new Date(field.value).getTime());
    windowChanged(field);
  } else if (field.matches("[data-slug-from]")) {
    field.removeAttribute("data-slug-of");
    slugTyped().value = field.value && "on";
  } else if (field.id) {
    const address = document.querySelector('[data-slug-of="#' + CSS.escape(field.id) + '"]');
    if (address) {
      address.value = slug(field.value);
    }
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
}

setUp();
document.addEventListener("htmx:load", setUp);

/* A status page's sections: adding or moving one sends the form and shows
   it again. The focus goes to the same button of the section that moved, so
   it can be pressed again, and to a new section's name, which is typed next. */
document.addEventListener("htmx:afterSettle", (event) => {
  const parameters = event.detail.requestConfig?.parameters;
  const op = parameters?.op ?? parameters?.get?.("op");
  const names = document.querySelectorAll(".section-list input");
  if (!op || !names.length) {
    return;
  }
  const [kind, n] = op.split(":");
  const at = { add: names.length, up: n - 1, down: Number(n) + 1, remove: Math.max(1, n - 1) }[kind];
  // At either end the button is off, and a last section has none.
  const found = ["#section-" + kind + "-" + at, "#section-" + (kind === "up" ? "down" : "up") + "-" + at, "#section-down-" + at, "#section-add"]
    .map((id) => document.querySelector(id))
    .find((button) => button && !button.disabled);
  const target = kind === "add" ? names[names.length - 1] : found;
  requestAnimationFrame(() => {
    target?.focus({ preventScroll: true });
    target?.scrollIntoView({ block: "nearest" });
    if (kind === "add") {
      target?.select();
    }
  });
});
