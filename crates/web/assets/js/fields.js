// The monitor form. Picking another kind of check swaps in that kind's
// fields: its own at #check-fields, and out of band the schedule and the
// advanced options further down. What was already typed is kept where the
// new fields have one of the same name, and an address moves to the field
// for it, so trying another kind loses nothing. The values never leave the
// page: they may hold secrets, such as a header or a URL's query.
//
// It also completes a web address, suggests the name the server would give
// and keeps the summary beside "Advanced" true, and it fills fields in for
// people: the usual lengths of time and the tags in use are buttons beside
// their fields.

const FIELDS = "check-fields";
const PARTS = "#check-fields, #schedule-fields, #advanced-fields";
const NAMED = "input[name], select[name], textarea[name]";

const typed = new Map();

/** Every field that depends on the kind of check. */
function parts() {
  return Array.from(document.querySelectorAll(PARTS)).flatMap((part) => Array.from(part.querySelectorAll(NAMED)));
}

function field(name) {
  return document.getElementById("f-" + name);
}

function value(name) {
  return field(name)?.value.trim() ?? "";
}

function kind() {
  return document.querySelector("#f-type input:checked")?.value;
}

function changed(input) {
  if (input.type === "checkbox") {
    return input.checked !== input.defaultChecked;
  }
  if (input instanceof HTMLSelectElement) {
    return !input.selectedOptions[0]?.defaultSelected;
  }
  return input.value !== input.defaultValue;
}

// "example.com" means the website there, as on the server, which refuses
// "http//example.com" for its missing colon.
function withScheme(address) {
  return !address || /^(https?[:;]*\/\/|https?:|[^/?#:]*:\/\/)/i.test(address) ? address : "https://" + address;
}

function hostOf(address) {
  try {
    return new URL(withScheme(address)).hostname;
  } catch {
    return "";
  }
}

// What the server names a monitor without a name.
function suggested() {
  const host = value("host");
  if (field("url")) {
    return hostOf(value("url"));
  }
  if (host && kind() === "tcp" && value("port")) {
    return (host.includes(":") ? "[" + host + "]" : host) + ":" + value("port");
  }
  return host || value("dns_name");
}

// A value as `MonitorForm::held` has them.
const HOLDS = {
  timeout: (input) => input.value.trim() + " s",
  headers: (input) => input.value.split("\n").filter((line) => line.trim()).length || "none",
  follow_redirects: (input) => (input.checked ? "followed" : "not followed"),
  sni: (input) => input.value.trim() || "as above",
};

function describe() {
  const name = field("name");
  if (name && document.getElementById(FIELDS)) {
    name.placeholder = suggested();
  }
  document.querySelectorAll("[data-holds]").forEach((held) => {
    const input = field(held.dataset.holds);
    if (input) {
      held.textContent = (HOLDS[held.dataset.holds] ?? ((other) => other.value.trim()))(input);
    }
  });
}

// The address typed for one kind, for the fields of another that has none.
function carryAddress() {
  const from = typed.get("url") ? hostOf(typed.get("url")) : typed.get("host") || typed.get("dns_name");
  const [url, host, name] = [field("url"), field("host"), field("dns_name")];
  if (!from) {
    return;
  }
  if (url && !url.value) {
    url.value = "https://" + (from.includes(":") && !from.startsWith("[") ? "[" + from + "]" : from);
  }
  if (host && !host.value) {
    host.value = from.replace(/^\[|\]$/g, "");
  }
  // An IP address has no records of its own.
  if (name && !name.value && !/^[\d.]+$|:/.test(from)) {
    name.value = from;
  }
}

document.addEventListener("htmx:beforeSwap", (event) => {
  const target = event.detail.target;
  if (target?.id !== FIELDS) {
    // Another page, or this form back with errors and its own values.
    if (event.detail.shouldSwap && target?.contains(document.getElementById(FIELDS))) {
      typed.clear();
    }
    return;
  }
  // The type's own defaults stay behind, unless the server filled the form
  // in: then what it holds is the monitor's, not the type's. A link that
  // starts a new one fills in no more than what to check.
  const filled = target.hasAttribute("data-filled");
  const start = target.dataset.filled === "start";
  target.removeAttribute("data-filled");
  parts().forEach((input) => {
    if ((filled && input.value && (!start || target.contains(input))) || typed.has(input.name) || changed(input)) {
      typed.set(input.name, input.type === "checkbox" ? input.checked : input.value);
    }
  });
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id !== FIELDS) {
    return;
  }
  parts().forEach((input) => {
    if (!typed.has(input.name)) {
      return;
    }
    if (input.type === "checkbox") {
      input.checked = typed.get(input.name);
    } else {
      input.value = typed.get(input.name);
    }
    // Never save an option that is set but folded away.
    const options = input.closest("details");
    if (options && changed(input)) {
      options.open = true;
    }
  });
  carryAddress();
  describe();
});

// While editing, the picker is folded away behind the kind it is; keep that
// line true as another is picked.
function showKind(radio) {
  const pick = radio.closest(".pick");
  const line = radio.closest(".kind-now")?.querySelector("summary");
  if (!pick || !line) {
    return;
  }
  ["svg", "b", ".hint"].forEach((part) => {
    line.querySelector(part).replaceWith(pick.querySelector(part).cloneNode(true));
  });
}

const UNITS = [
  [86400, "day"],
  [3600, "hour"],
  [60, "minute"],
  [1, "second"],
];

/** Seconds as people say them: 5400 is "1 hour 30 minutes". */
function spell(seconds) {
  const words = [];
  let rest = seconds;
  UNITS.forEach(([size, unit]) => {
    const n = Math.floor(rest / size);
    rest -= n * size;
    if (n) {
      words.push(n + " " + unit + (n === 1 ? "" : "s"));
    }
  });
  return words.join(" ");
}

function tagsOf(input) {
  return input.value.split(",").map((tag) => tag.trim()).filter(Boolean);
}

const same = (a, b) => a.toLowerCase() === b.toLowerCase();

/** Marks the choices that match what the fields hold now. */
function mark(root = document) {
  root.querySelectorAll("[data-fill]").forEach((button) => {
    const input = document.getElementById(button.dataset.fill);
    button.setAttribute("aria-pressed", String(input?.value.trim() === button.value));
  });
  root.querySelectorAll("[data-spell]").forEach((words) => {
    const seconds = Number(document.getElementById(words.dataset.spell)?.value);
    // Up to a minute the number says it all, and a lit preset says the rest.
    const said = root.querySelector('[data-fill="' + words.dataset.spell + '"][aria-pressed="true"]');
    words.textContent = !said && Number.isInteger(seconds) && seconds > 60 ? seconds + " seconds is " + spell(seconds) + "." : "";
  });
  const tags = field("tags");
  root.querySelectorAll("[data-tag]").forEach((button) => {
    button.setAttribute("aria-pressed", String(tagsOf(tags).some((tag) => same(tag, button.dataset.tag))));
  });
}

document.addEventListener("click", (event) => {
  const button = event.target instanceof Element ? event.target.closest("[data-fill], [data-tag]") : null;
  if (!button) {
    return;
  }
  let input;
  if (button.dataset.fill) {
    input = document.getElementById(button.dataset.fill);
    input.value = button.value;
  } else {
    input = field("tags");
    const tag = button.dataset.tag;
    const tags = tagsOf(input);
    const without = tags.filter((other) => !same(other, tag));
    input.value = (without.length < tags.length ? without : [...tags, tag]).join(", ");
  }
  input.dispatchEvent(new Event("input", { bubbles: true }));
});

document.addEventListener("input", (event) => {
  if (event.target.closest?.(".monitor-form")) {
    mark();
    describe();
  }
});

document.addEventListener("change", (event) => {
  if (event.target.matches?.('.kind-now input[name="type"]')) {
    showKind(event.target);
  }
  if (!event.target.closest?.(".monitor-form")) {
    return;
  }
  if (event.target === field("url")) {
    event.target.value = withScheme(value("url"));
  }
  describe();
});

mark();
document.addEventListener("htmx:afterSettle", () => mark());
