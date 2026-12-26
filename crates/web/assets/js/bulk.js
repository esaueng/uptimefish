// Bulk selection on the dashboard. Row checkboxes belong to the bulk form
// (form="bulk"). The action bar shows once a row is ticked; this keeps its
// select-all box and count in step, and keeps the selection across the
// table's periodic refresh.
//
// Check now, Pause and Resume keep the page and the selection, so one can
// follow another; the rest load the list again.
//
// Filtering swaps the whole list, bulk form included, so elements are
// looked up when used, never kept, and listeners are on the document.

import { act } from "./actions.js";

function form() {
  return document.getElementById("bulk");
}

function boxes() {
  return Array.from(document.querySelectorAll('input.select-box[form="bulk"]'));
}

function update() {
  const bar = form();
  if (!bar) {
    return;
  }
  const all = boxes();
  const checked = all.filter((box) => box.checked);
  if (checked.length === 0 && bar.contains(document.activeElement)) {
    // The bar is about to hide what has the focus: "All", or "Clear".
    all.find((box) => box.offsetParent)?.focus({ preventScroll: true });
  }
  bar.hidden = checked.length === 0;
  const count = document.getElementById("bulk-count");
  if (count) {
    count.textContent = checked.length === 1 ? "1 selected" : checked.length + " selected";
  }
  const every = document.getElementById("select-all");
  if (every) {
    every.checked = all.length > 0 && checked.length === all.length;
    every.indeterminate = checked.length > 0 && checked.length < all.length;
  }
  document.getElementById("monitor-table")?.classList.toggle("selecting", checked.length > 0);
}

let kept = new Set();

document.addEventListener("change", (event) => {
  if (event.target.id === "select-all") {
    boxes().forEach((box) => {
      box.checked = event.target.checked;
    });
  }
  if (event.target.id === "select-all" || event.target.matches("input.select-box")) {
    update();
  }
});

document.addEventListener("click", (event) => {
  if (event.target.closest("#bulk-clear")) {
    boxes().forEach((box) => {
      box.checked = false;
    });
    update();
  }
});

document.addEventListener("htmx:beforeSwap", (event) => {
  if (event.detail.target?.id === "monitor-table") {
    kept = new Set(boxes().filter((box) => box.checked).map((box) => box.value));
  }
});

document.addEventListener("htmx:afterSwap", (event) => {
  const id = event.detail.target?.id || event.detail.elt?.id;
  if (id === "monitor-table") {
    boxes().forEach((box) => {
      box.checked = kept.has(box.value);
    });
  }
  // After a refresh or a filter, which replaces the bulk form too.
  update();
});
// And once settled, as htmx then puts back the server's own classes.
document.addEventListener("htmx:afterSettle", update);

// Enter on a row's box ticks it. It would press the form's first button,
// and check every monitor chosen.
document.addEventListener("keydown", (event) => {
  if (event.key === "Enter" && event.target.matches?.("input.select-box, #select-all")) {
    event.preventDefault();
    event.target.click();
  }
});

document.addEventListener("submit", (event) => {
  // Not `event.target.id`: the rows' checkboxes are named "id" and belong to
  // the form, so that is the checkboxes.
  if (event.target !== form()) {
    return;
  }
  if (event.submitter?.name === "do") {
    event.preventDefault();
    event.stopImmediatePropagation();
    const data = new FormData(event.target);
    data.append("do", event.submitter.value);
    act("/monitors/bulk", data, event.submitter.dataset.busy);
    return;
  }
  const action = event.target.querySelector("select[name=action]")?.value;
  const n = boxes().filter((box) => box.checked).length;
  if (action === "delete" && !window.confirm("Delete " + n + (n === 1 ? " monitor" : " monitors") + " and their history?")) {
    event.preventDefault();
    event.stopImmediatePropagation();
  }
}, true);

update();
