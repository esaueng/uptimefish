// Changing a monitor's check type swaps in that type's fields. What was
// already typed is kept where the new fields have one of the same name, so
// trying another type loses nothing. The values never leave the page: they
// may hold secrets, such as a header or a URL's query.

const FIELDS = "check-fields";

let typed = new Map();

document.addEventListener("htmx:beforeSwap", (event) => {
  if (event.detail.target?.id !== FIELDS) {
    return;
  }
  // Only what was changed: an untouched field takes the new type's default.
  event.detail.target.querySelectorAll("input[name], select[name], textarea[name]").forEach((field) => {
    if (field.type === "checkbox") {
      if (field.checked !== field.defaultChecked) {
        typed.set(field.name, field.checked);
      }
    } else if (field instanceof HTMLSelectElement) {
      if (!field.selectedOptions[0]?.defaultSelected) {
        typed.set(field.name, field.value);
      }
    } else if (field.value !== field.defaultValue) {
      typed.set(field.name, field.value);
    }
  });
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id !== FIELDS) {
    // Another page or form: nothing typed before belongs to it.
    if (!document.getElementById(FIELDS)) {
      typed = new Map();
    }
    return;
  }
  typed.forEach((value, name) => {
    const field = event.detail.target.querySelector('[name="' + name + '"]');
    if (field?.type === "checkbox") {
      field.checked = value;
    } else if (field) {
      field.value = value;
    }
  });
});
