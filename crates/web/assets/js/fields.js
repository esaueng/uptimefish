// Changing a monitor's check type swaps in that type's fields. What was
// already typed is kept where the new fields have one of the same name, so
// trying another type loses nothing. The values never leave the page: they
// may hold secrets, such as a header or a URL's query.

const FIELDS = "check-fields";
const NAMED = "input[name], select[name], textarea[name]";

const typed = new Map();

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
  target.querySelectorAll(NAMED).forEach((field) => {
    if (filled || typed.has(field.name) || changed(field)) {
      typed.set(field.name, field.type === "checkbox" ? field.checked : field.value);
    }
  });
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id !== FIELDS) {
    return;
  }
  event.detail.target.querySelectorAll(NAMED).forEach((field) => {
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
