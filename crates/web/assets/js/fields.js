// The monitor form. Changing what to check swaps in that type's fields.
// What was already typed is kept where the new fields have one of the same
// name, and an address moves to the field for it, so trying another type
// loses nothing. The values never leave the page: they may hold secrets,
// such as a header or a URL's query.
//
// It also completes a web address, suggests the name the server would give,
// and keeps the summary beside "More settings" true.

const FIELDS = "check-fields";
const NAMED = "input[name], select[name], textarea[name]";

const typed = new Map();

function field(name) {
  return document.getElementById("f-" + name);
}

function value(name) {
  return field(name)?.value.trim() ?? "";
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
  if (host && value("type") === "tcp" && value("port")) {
    return (host.includes(":") ? "[" + host + "]" : host) + ":" + value("port");
  }
  return host || value("dns_name");
}

// A number with its noun, as `MonitorForm::held` has them.
const HOLDS = {
  timeout: (input) => input.value.trim() + " s",
  failure_threshold: (input) => input.value.trim() + (input.value.trim() === "1" ? " failure" : " failures"),
  headers: (input) => input.value.split("\n").filter((line) => line.trim()).length || "none",
  follow_redirects: (input) => (input.checked ? "followed" : "not followed"),
  sni: (input) => input.value.trim() || "the host",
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

document.addEventListener("input", (event) => {
  if (event.target.closest?.(".monitor-form")) {
    describe();
  }
});

document.addEventListener("change", (event) => {
  if (!event.target.closest?.(".monitor-form")) {
    return;
  }
  if (event.target === field("url")) {
    event.target.value = withScheme(value("url"));
  }
  describe();
});

// The address typed for one type, for the fields of another that has none.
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
  // in: then what it holds is the monitor's, not the type's.
  const filled = target.hasAttribute("data-filled");
  target.removeAttribute("data-filled");
  target.querySelectorAll(NAMED).forEach((input) => {
    if ((filled && input.value) || typed.has(input.name) || changed(input)) {
      typed.set(input.name, input.type === "checkbox" ? input.checked : input.value);
    }
  });
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id !== FIELDS) {
    return;
  }
  event.detail.target.querySelectorAll(NAMED).forEach((input) => {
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
