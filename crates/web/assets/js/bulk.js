// Bulk selection on the dashboard. Row checkboxes belong to the bulk form
// (form="bulk"); this keeps the select-all box, the selected count and
// the action bar in step, and keeps the selection across the table's
// periodic refresh.

const form = document.getElementById("bulk");

function boxes() {
  return Array.from(document.querySelectorAll('input.select-box[form="bulk"]'));
}

function update() {
  if (!form) {
    return;
  }
  const all = boxes();
  const checked = all.filter((box) => box.checked);
  const bar = document.getElementById("bulkbar");
  const count = document.getElementById("bulk-count");
  const every = document.getElementById("select-all");
  if (bar) {
    bar.hidden = checked.length === 0;
  }
  if (count) {
    count.textContent = checked.length === 1 ? "1 selected" : checked.length + " selected";
  }
  if (every) {
    every.checked = all.length > 0 && checked.length === all.length;
    every.indeterminate = checked.length > 0 && checked.length < all.length;
  }
  document.getElementById("monitor-table")?.classList.toggle("selecting", checked.length > 0);
}

let kept = new Set();

if (form) {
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

  document.body.addEventListener("htmx:beforeSwap", (event) => {
    if (event.detail.target?.id === "monitor-table") {
      kept = new Set(boxes().filter((box) => box.checked).map((box) => box.value));
    }
  });

  document.body.addEventListener("htmx:afterSwap", (event) => {
    if (event.detail.target?.id === "monitor-table" || event.detail.elt?.id === "monitor-table") {
      boxes().forEach((box) => {
        box.checked = kept.has(box.value);
      });
      update();
    }
  });

  document.getElementById("bulk-clear")?.addEventListener("click", () => {
    boxes().forEach((box) => {
      box.checked = false;
    });
    update();
  });

  form.addEventListener("submit", (event) => {
    const action = form.querySelector("select[name=action]")?.value;
    const n = boxes().filter((box) => box.checked).length;
    if (action === "delete" && !window.confirm("Delete " + n + (n === 1 ? " monitor" : " monitors") + " and their history?")) {
      event.preventDefault();
      event.stopImmediatePropagation();
    }
  }, true);

  update();
}
