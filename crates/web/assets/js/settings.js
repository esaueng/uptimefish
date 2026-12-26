// What the pages under Settings, Status pages and Maintenance add to their
// forms and lists. Without it the forms still work: every box can be ticked
// and every time typed.
//
// Long lists of boxes to tick: inside [data-chooser], next to a search
// field from filters.js, data-choose="shown" ticks what the search shows and
// data-choose="none" unticks everything. [data-chosen] says how many are
// ticked, and how many of those the search hides, because they are saved
// too.
//
// Times of a maintenance window: they are typed in UTC. [data-window-words]
// says what they are for the reader, and data-length="60" ends the window
// 60 minutes after it starts.

import { ahead, ago, lengthWords, localSpan } from "./time.js";

const MINUTE = 60000;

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

/** A datetime-local field's value as the UTC time it stands for. */
function time(form, name) {
  const date = new Date((form.elements[name]?.value || "") + "Z");
  return Number.isNaN(date.getTime()) ? null : date;
}

function windowWords(note) {
  const form = note.closest("form");
  const starts = time(form, "starts_at");
  const ends = time(form, "ends_at");
  const minutes = starts && ends ? Math.round((ends - starts) / MINUTE) : 0;
  form.querySelectorAll("[data-length]").forEach((button) => {
    button.setAttribute("aria-pressed", String(minutes === Number(button.dataset.length)));
  });
  const words = [];
  // The server may have said that the end comes too soon: once is enough.
  const told = minutes <= 0 && form.querySelector("#e-ends_at");
  if (starts && ends && !told) {
    const wait = (starts - Date.now()) / 1000;
    const start = wait > 0 ? "Starts " + ahead(wait) : "Started " + ago(-wait);
    words.push(minutes > 0 ? start + " and lasts " + lengthWords(minutes) + "." : "The end must be after the start.");
    if (minutes > 0 && (starts.getTimezoneOffset() !== 0 || ends.getTimezoneOffset() !== 0)) {
      words.push("In your time zone: " + localSpan(starts, ends) + ".");
    }
  }
  note.hidden = words.length === 0;
  if (note.textContent !== words.join(" ")) {
    note.textContent = words.join(" ");
  }
}

function update() {
  document.querySelectorAll("[data-chooser]").forEach(count);
  document.querySelectorAll("[data-window-words]").forEach(windowWords);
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
  const length = event.target.closest("[data-length]");
  if (length) {
    const form = length.closest("form");
    const starts = time(form, "starts_at");
    if (starts) {
      const ends = new Date(starts.getTime() + Number(length.dataset.length) * MINUTE);
      form.elements.ends_at.value = ends.toISOString().slice(0, 16);
      update();
    } else {
      // Nothing to count from yet: that comes first.
      form.elements.starts_at?.focus();
    }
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

update();
document.addEventListener("htmx:afterSwap", update);
