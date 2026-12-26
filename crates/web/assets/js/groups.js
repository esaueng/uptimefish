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

// Keep row summaries open across the 30-second table refresh. A filter
// replaces the entire list, so it starts with the summaries closed.
function showChecks(button, open) {
  const details = document.getElementById(button.getAttribute("aria-controls"));
  if (details) {
    button.setAttribute("aria-expanded", String(open));
    details.hidden = !open;
  }
}

document.addEventListener("click", (event) => {
  const button = event.target.closest(".row-toggle");
  if (button) {
    showChecks(button, button.getAttribute("aria-expanded") !== "true");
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

let expanded = new Set();
let folded = [];
let focused = null;
document.addEventListener("htmx:beforeSwap", (event) => {
  if (event.detail.target?.id === "monitor-table") {
    const active = document.activeElement;
    focused = event.detail.target.contains(active) ? selectorOf(active) : null;
    const buttons = event.detail.target.querySelectorAll('.row-toggle[aria-expanded="true"]');
    expanded = new Set(Array.from(buttons, (button) => button.getAttribute("aria-controls")));
    folded = Array.from(event.detail.target.querySelectorAll("tbody.collapsed"), (body) => body.id);
  }
});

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
  if (event.detail.target?.id === "monitor-table") {
    document.querySelectorAll("#monitor-table .row-toggle").forEach((button) => {
      if (expanded.has(button.getAttribute("aria-controls"))) {
        showChecks(button, true);
      }
    });
    expanded.clear();
    fold();
    // Last, once a summary's link is visible again.
    if (focused && document.activeElement === document.body) {
      document.querySelector("#monitor-table " + focused)?.focus({ preventScroll: true });
    }
    focused = null;
  }
});
