// The channel form. Picking another kind swaps in that kind's fields; what
// was typed for each kind is kept while the form is open, so looking at
// another loses nothing. Each kind gets back only its own, as a Slack URL is
// no use to Discord. The values never leave the page: most are secrets.

const NAMED = "input[name], textarea[name]";

/** What was typed, by kind and then by field name. */
const typed = new Map();

function fieldsIn(target) {
  return target.id === "kind-fields" ? target.querySelector("[data-kind]") : null;
}

document.addEventListener("htmx:beforeSwap", (event) => {
  const { target, shouldSwap } = event.detail;
  if (!target || !shouldSwap) {
    return;
  }
  const fields = fieldsIn(target);
  if (fields) {
    typed.set(
      fields.dataset.kind,
      new Map(Array.from(fields.querySelectorAll(NAMED), (field) => [field.name, field.type === "checkbox" ? field.checked : field.value])),
    );
  } else if (target.querySelector("#kind-fields")) {
    // Another page, or this form back with errors and its own values.
    typed.clear();
  }
});

document.addEventListener("htmx:afterSwap", (event) => {
  const fields = event.detail.target && fieldsIn(event.detail.target);
  const kept = fields && typed.get(fields.dataset.kind);
  if (!kept) {
    return;
  }
  fields.querySelectorAll(NAMED).forEach((field) => {
    if (!kept.has(field.name)) {
      return;
    }
    if (field.type === "checkbox") {
      field.checked = kept.get(field.name);
    } else {
      field.value = kept.get(field.name);
    }
  });
});
