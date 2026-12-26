// Collapsible monitor groups on the dashboard. A group header's button
// toggles its rows and aria-expanded; collapsed groups are remembered in
// the uf_collapsed cookie, so the server renders them collapsed on the
// next load and on every refresh, without a flash.

const COOKIE = "uf_collapsed";

function collapsed() {
  const match = document.cookie.match(/(?:^|;\s*)uf_collapsed=([^;]*)/);
  return new Set(match && match[1] ? decodeURIComponent(match[1]).split(".") : []);
}

function save(keys) {
  const value = Array.from(keys).filter((key) => /^[a-z0-9]+$/.test(key)).slice(0, 200).join(".");
  const secure = location.protocol === "https:" ? "; Secure" : "";
  document.cookie = COOKIE + "=" + value + "; Path=/; Max-Age=31536000; SameSite=Lax" + secure;
}

document.addEventListener("click", (event) => {
  const toggle = event.target.closest("[data-group-toggle]");
  if (!toggle) {
    return;
  }
  const body = toggle.closest("tbody");
  const open = toggle.getAttribute("aria-expanded") !== "true";
  toggle.setAttribute("aria-expanded", String(open));
  body.classList.toggle("collapsed", !open);
  if (document.querySelector("#monitors .active-filters")) {
    // Filtering opens every group; that says nothing about the whole list.
    return;
  }
  const keys = collapsed();
  if (open) {
    keys.delete(toggle.dataset.groupToggle);
  } else {
    keys.add(toggle.dataset.groupToggle);
  }
  save(keys);
});

// A row's details are asked for when it is opened; the table carries them
// only for the rows that were open when it refreshed.

/** The monitors whose rows are open. */
export function openRows() {
  const open = document.querySelectorAll('#monitor-table .row-toggle[aria-expanded="true"]');
  return Array.from(open, (button) => button.id.slice("toggle-".length));
}

/** Opens or closes a monitor's row; settles once its details are there. */
export async function showRow(id, open) {
  const button = document.querySelector("#toggle-" + id);
  const row = document.querySelector("#checks-" + id);
  if (!button || !row) {
    return;
  }
  button.setAttribute("aria-expanded", String(open));
  row.hidden = !open;
  const cell = row.cells[0];
  if (!open || cell.querySelector(".check-summary")) {
    return;
  }
  const note = document.createElement("p");
  note.className = "row-note";
  note.textContent = "Loading…";
  cell.replaceChildren(note);
  await window.htmx.ajax("GET", "/fragments/monitors/" + id, { source: cell, target: cell, swap: "innerHTML" }).catch(() => {});
  note.textContent = "This did not load. Close it and try again.";
}

document.addEventListener("click", (event) => {
  const button = event.target.closest(".row-toggle");
  if (button) {
    showRow(button.id.slice("toggle-".length), button.getAttribute("aria-expanded") !== "true");
  }
});

document.addEventListener("htmx:configRequest", (event) => {
  if (event.detail.elt.id === "monitor-table") {
    const open = openRows();
    if (open.length) {
      event.detail.parameters.open = open.join(".");
    }
  }
});

// The refresh replaces every row, so the focused control is found again by
// what names it, or keyboard users would start over from the page's top.
function selectorOf(control) {
  if (control.id) {
    return "#" + CSS.escape(control.id);
  }
  const name = ["data-group-toggle", "href", "value"].find((attribute) => control.hasAttribute(attribute));
  return name ? control.localName + "[" + name + '="' + CSS.escape(control.getAttribute(name)) + '"]' : null;
}

let expanded = null;
let folded = [];
let focused = null;
document.addEventListener("htmx:beforeSwap", (event) => {
  const { target, xhr } = event.detail;
  if (target?.id === "monitor-table") {
    const active = document.activeElement;
    focused = target.contains(active) ? selectorOf(active) : null;
    expanded = new Set(openRows());
    folded = Array.from(target.querySelectorAll("tbody.collapsed"), (body) => body.id);
  } else if (target?.closest(".row-details") && xhr.status >= 400) {
    event.detail.shouldSwap = false; // An error page does not fit in a row.
  }
});

// Groups folded by hand in a filtered list, which no cookie remembers.
function fold() {
  folded.forEach((id) => {
    const body = document.getElementById(id);
    body?.classList.add("collapsed");
    body?.querySelector("[data-group-toggle]")?.setAttribute("aria-expanded", "false");
  });
}

// Again once settled, when htmx puts back the server's own classes.
document.addEventListener("htmx:afterSettle", (event) => {
  if (event.detail.target?.id === "monitor-table") {
    fold();
    folded = [];
  }
});

document.addEventListener("htmx:afterSwap", (event) => {
  // Once: the event comes for every piece the answer replaced.
  if (event.detail.target?.id === "monitor-table" && expanded) {
    // Rows opened or closed while the refresh was on its way.
    const sent = new Set(openRows());
    expanded.forEach((id) => sent.has(id) || showRow(id, true));
    sent.forEach((id) => expanded.has(id) || showRow(id, false));
    expanded = null;
    fold();
    // Last, once a summary's link is visible again.
    if (focused && document.activeElement === document.body) {
      document.querySelector("#monitor-table " + focused)?.focus({ preventScroll: true });
    }
    focused = null;
  }
});

// A dialog gives the focus back to what had it, which a refresh behind it
// may have replaced.
let opener = null;
document.addEventListener("focusout", (event) => {
  if (event.relatedTarget?.closest("dialog") && !event.target.closest("dialog")) {
    opener = event.target.closest("#monitor-table") && { control: event.target, selector: selectorOf(event.target) };
  }
});
document.addEventListener(
  "close",
  () => {
    if (opener?.selector && !opener.control.isConnected) {
      document.querySelector("#monitor-table " + opener.selector)?.focus({ preventScroll: true });
    }
    opener = null;
  },
  true,
);
