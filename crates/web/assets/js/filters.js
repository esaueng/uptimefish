// Filters.
//
// The Monitors list: a choice in the Filter menu replaces the whole list,
// menu included. This opens the menu again where it was, so several choices
// can be made in one go, and gives the focus back to the box just ticked.
//
// Short lists (channels, users and so on) are filtered right here:
//   <input type="search" data-list-filter="#channel-list">
// hides the items of that list without the words typed: [data-item]
// elements, searched by the words in that attribute, or else by their text.
// An element with data-list-empty="#channel-list" shows when none are left.

let open = null;
let asked = "";
let typed = null;
// What to search for once the list has settled, and the request of a link,
// such as a status, that the search waits for.
let searchAgain = false;
let link = null;

function search() {
  return document.querySelector("#monitors [data-page-search]");
}

document.addEventListener("htmx:beforeRequest", (event) => {
  if (event.detail.target?.id === "monitors") {
    asked = search()?.value ?? "";
    link = event.detail.elt.id === "filters" ? null : event.detail.xhr;
  }
});

// Searching while the list of a link is on its way would ask without what
// the link chose, and stop it. What is typed is searched when it arrives.
document.addEventListener("htmx:confirm", (event) => {
  if (link && event.detail.elt.id === "filters" && event.detail.triggeringEvent?.type === "input") {
    event.preventDefault();
  }
});

document.addEventListener("htmx:afterRequest", (event) => {
  if (link && event.detail.xhr === link) {
    link = null;
    if (!event.detail.successful && search() && search().value !== asked) {
      search().form.requestSubmit();
    }
  }
});

document.addEventListener("htmx:beforeSwap", (event) => {
  if (event.detail.target?.id !== "monitors") {
    return;
  }
  // Typed while the answer was on its way, into a field about to go.
  const now = search()?.value ?? "";
  typed = now === asked ? null : { value: now, from: search().selectionStart, to: search().selectionEnd };
  const menu = event.detail.target.querySelector("details.filter[open]");
  open = menu && {
    focus: menu.contains(document.activeElement) ? document.activeElement.id : "",
    scroll: menu.querySelector(".menu-panel")?.scrollTop ?? 0,
  };
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id !== "monitors") {
    return;
  }
  const field = search();
  if (field && typed !== null) {
    field.value = typed.value;
    if (document.activeElement === field) {
      field.setSelectionRange(typed.from, typed.to);
    }
    searchAgain = true;
  }
  typed = null;
  if (!open) {
    return;
  }
  const was = open;
  open = null;
  const menu = document.querySelector("#monitors details.filter");
  if (!menu) {
    return;
  }
  menu.classList.add("is-kept"); // Without its animation.
  menu.open = true;
  menu.querySelector(".menu-panel").scrollTop = was.scroll;
  if (was.focus) {
    document.getElementById(was.focus)?.focus({ preventScroll: true });
  }
});

// Not before it has settled: until then the new form listens to nothing.
document.addEventListener("htmx:afterSettle", (event) => {
  if (event.detail.target?.id === "monitors" && searchAgain) {
    searchAgain = false;
    search()?.form.requestSubmit();
  }
});

// Both lists, Monitors and Incidents: what was pressed may be gone once it
// has done its work, such as a filter taken away. The focus then goes to
// what is nearest to it, not to the top of the page, and a live region says
// what the filters left.
const LISTS = ["monitors", "incidents", "incident-results"];
let left = "";

document.addEventListener("htmx:beforeSwap", (event) => {
  const target = event.detail.target;
  if (LISTS.includes(target?.id)) {
    const active = document.activeElement;
    left = !target.contains(active) ? "" : active.closest("details.sort") ? "#sort-toggle" : ".active-filters a";
  }
});

function shown() {
  const list = document.querySelector("#monitors, #incidents");
  const chip = list?.querySelector('.chips [aria-current="true"]:not(#chip-all)');
  const text = (list?.querySelector(".empty-state h2") || list?.querySelector(".active-filters .shown") || chip)?.innerText;
  return text?.replace(/\s+/g, " ").trim() || "All shown";
}

document.addEventListener("htmx:afterSettle", (event) => {
  if (!LISTS.includes(event.detail.target?.id)) {
    return;
  }
  if (left && document.activeElement === document.body) {
    const near = document.querySelector(left) || document.querySelector('.chips [aria-current]:not([aria-current="false"])');
    near?.focus({ preventScroll: true });
  }
  left = "";
  // The list's own refresh has nothing to announce.
  if (event.detail.requestConfig?.elt?.id === "incident-results") {
    return;
  }
  const status = document.getElementById("list-status");
  const now = shown();
  if (status && status.textContent !== now) {
    status.textContent = now;
  }
});

function narrow(field) {
  const list = document.querySelector(field.dataset.listFilter);
  if (!list) {
    return;
  }
  const words = field.value.toLowerCase().split(/\s+/).filter(Boolean);
  let shown = 0;
  list.querySelectorAll("[data-item]").forEach((item) => {
    const text = (item.dataset.item || item.textContent).toLowerCase();
    item.hidden = !words.every((word) => text.includes(word));
    shown += item.hidden ? 0 : 1;
  });
  document.querySelectorAll('[data-list-empty="' + field.dataset.listFilter + '"]').forEach((note) => {
    note.hidden = shown > 0;
  });
}

document.addEventListener("input", (event) => {
  if (event.target.matches?.("[data-list-filter]")) {
    narrow(event.target);
  }
});

function narrowAll() {
  document.querySelectorAll("[data-list-filter]").forEach(narrow);
}

// The browser may put back what was typed when someone returns to the page,
// and a list that was refreshed comes back whole.
narrowAll();
document.addEventListener("htmx:afterSwap", narrowAll);
