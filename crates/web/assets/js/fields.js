// The monitor form. Picking another kind of check swaps in that kind's
// fields: its own at #check-fields, and out of band the schedule and the
// advanced options further down. What was already typed is kept where the
// new fields have one of the same name, so trying another kind loses
// nothing. The values never leave the page: they may hold secrets, such as
// a header or a URL's query.
//
// It also fills fields in for people: the usual lengths of time and the
// tags in use are buttons beside their fields.

const FIELDS = "check-fields";
const PARTS = "#check-fields, #schedule-fields, #advanced-fields";
const NAMED = "input[name], select[name], textarea[name]";

const typed = new Map();

/** Every field that depends on the kind of check. */
function parts() {
  return Array.from(document.querySelectorAll(PARTS)).flatMap((part) => Array.from(part.querySelectorAll(NAMED)));
}

function changed(field) {
  if (field.type === "checkbox") {
    return field.checked !== field.defaultChecked;
  }
  if (field instanceof HTMLSelectElement) {
    return !field.selectedOptions[0]?.defaultSelected;
  }
  return field.value !== field.defaultValue;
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
  parts().forEach((field) => {
    if (filled || typed.has(field.name) || changed(field)) {
      typed.set(field.name, field.type === "checkbox" ? field.checked : field.value);
    }
  });
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id !== FIELDS) {
    return;
  }
  parts().forEach((field) => {
    if (!typed.has(field.name)) {
      return;
    }
    if (field.type === "checkbox") {
      field.checked = typed.get(field.name);
    } else {
      field.value = typed.get(field.name);
    }
    // Never save an option that is set but folded away.
    const options = field.closest("details");
    if (options && changed(field)) {
      options.open = true;
    }
  });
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

function tagsOf(field) {
  return field.value.split(",").map((tag) => tag.trim()).filter(Boolean);
}

const same = (a, b) => a.toLowerCase() === b.toLowerCase();

/** Marks the choices that match what the fields hold now. */
function mark(root = document) {
  root.querySelectorAll("[data-fill]").forEach((button) => {
    const field = document.getElementById(button.dataset.fill);
    button.setAttribute("aria-pressed", String(field?.value.trim() === button.value));
  });
  root.querySelectorAll("[data-spell]").forEach((words) => {
    const seconds = Number(document.getElementById(words.dataset.spell)?.value);
    // Up to a minute the number says it all, and a lit preset says the rest.
    const said = root.querySelector('[data-fill="' + words.dataset.spell + '"][aria-pressed="true"]');
    words.textContent = !said && Number.isInteger(seconds) && seconds > 60 ? seconds + " seconds is " + spell(seconds) + "." : "";
  });
  const tags = document.getElementById("f-tags");
  root.querySelectorAll("[data-tag]").forEach((button) => {
    button.setAttribute("aria-pressed", String(tagsOf(tags).some((tag) => same(tag, button.dataset.tag))));
  });
}

document.addEventListener("click", (event) => {
  const button = event.target instanceof Element ? event.target.closest("[data-fill], [data-tag]") : null;
  if (!button) {
    return;
  }
  let field;
  if (button.dataset.fill) {
    field = document.getElementById(button.dataset.fill);
    field.value = button.value;
  } else {
    field = document.getElementById("f-tags");
    const tag = button.dataset.tag;
    const tags = tagsOf(field);
    const without = tags.filter((other) => !same(other, tag));
    field.value = (without.length < tags.length ? without : [...tags, tag]).join(", ");
  }
  field.dispatchEvent(new Event("input", { bubbles: true }));
});

document.addEventListener("input", (event) => {
  if (event.target.closest?.(".monitor-form")) {
    mark();
  }
});

document.addEventListener("change", (event) => {
  if (event.target.matches?.('.kind-now input[name="type"]')) {
    showKind(event.target);
  }
});

mark();
document.addEventListener("htmx:afterSettle", () => mark());
