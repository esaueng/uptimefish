// What the pages under Settings, Status pages and Maintenance add to their
// lists. Without it every box can still be ticked and every row read.
//
// Boxes to tick: inside [data-chooser], next to a search field from
// filters.js where there are many, data-choose="shown" ticks what the search
// shows and data-choose="none" unticks everything. [data-chosen] says how
// many are ticked, and how many of those the search hides, because they are
// saved too.
//
// Lists in parts, such as the maintenance windows: a part whose rows are all
// searched away goes with its heading, and one that is folded opens while
// the search finds something in it.

function boxes(chooser) {
  return [...chooser.querySelectorAll('[data-item] input[type="checkbox"]')];
}

const isShown = (box) => !box.closest("[data-item]").hidden;

function count(chooser) {
  const note = chooser.querySelector("[data-chosen]");
  if (!note) {
    return;
  }
  const all = boxes(chooser);
  const ticked = all.filter((box) => box.checked);
  const unseen = ticked.filter((box) => !isShown(box)).length;
  const words = ticked.length + " of " + all.length + " chosen" + (unseen > 0 ? ", " + unseen + " not shown here" : "");
  // It is read out when it changes, so leave it alone when it has not.
  if (note.textContent !== words) {
    note.textContent = words;
  }
  note.classList.toggle("has-unseen", unseen > 0);
}

const opened = new WeakSet();

function parts(field) {
  const list = document.querySelector(field.dataset.listFilter);
  const searching = field.value.trim() !== "";
  list?.querySelectorAll("section, details.fold").forEach((part) => {
    const left = part.querySelector("[data-item]:not([hidden])");
    part.hidden = searching && !left;
    if (!part.matches("details")) {
      return;
    }
    if (searching && left && !part.open) {
      part.open = true;
      opened.add(part);
    } else if (!searching && opened.delete(part)) {
      part.open = false;
    }
  });
}

function update() {
  document.querySelectorAll("[data-chooser]").forEach(count);
  document.querySelectorAll("[data-page-search][data-list-filter]").forEach(parts);
}

document.addEventListener("input", update);
document.addEventListener("change", update);

document.addEventListener("click", (event) => {
  const choose = event.target.closest("[data-choose]");
  if (choose) {
    const shown = choose.dataset.choose === "shown";
    boxes(choose.closest("[data-chooser]")).forEach((box) => {
      box.checked = shown ? box.checked || isShown(box) : false;
    });
    update();
    return;
  }
  // A row's menu closes when something in it is pressed, and the focus goes
  // back to its button rather than into a closed menu.
  const item = event.target.closest(".list details.menu [data-act]");
  if (item) {
    const menu = item.closest("details");
    menu.open = false;
    menu.querySelector("summary").focus({ preventScroll: true });
  }
});

document.addEventListener("keydown", (event) => {
  // Enter in a list's search field must not send the form it sits in.
  if (event.key === "Enter" && event.target.matches?.("[data-chooser] [data-list-filter]")) {
    event.preventDefault();
  }
});

// A list that refreshes itself keeps what was unfolded in it.
let unfolded = [];

document.addEventListener("htmx:beforeSwap", (event) => {
  const open = event.detail.target?.querySelectorAll?.("details[id][open]") ?? [];
  unfolded = [...open].map((details) => details.id);
});

document.addEventListener("htmx:afterSwap", (event) => {
  // Only what was asked for by itself: another page starts folded.
  if (event.detail.requestConfig?.triggeringEvent?.type === "uf-refresh") {
    unfolded.forEach((id) => document.getElementById(id)?.setAttribute("open", ""));
  }
  unfolded = [];
  update();
});

update();
