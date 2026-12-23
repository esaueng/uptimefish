// Bulk selection on the dashboard. Row checkboxes belong to the bulk form
// (form="bulk"). The action bar shows once a row is ticked; this keeps its
// select-all box and count in step, and keeps the selection across the
// table's periodic refresh.
//
// Filtering swaps the whole list, bulk form included, so elements are
// looked up when used, never kept, and listeners are on the document.
//
// Nothing here asks before a Delete: the server does, for every client.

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
  const words = checked.length + " selected";
  if (count && count.textContent !== words) {
    count.textContent = words; // Read out, so only when it changes.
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

update();
