// The aquarium at the foot of signed-in pages (fish look only; plain hides
// it with CSS, and reduced motion keeps the boat and gulls still). It is
// decoration: aria-hidden, never clickable, and paused while the tab is
// hidden.
//
// The account's sea needs no script: the server renders it on #fish-mood
// ("down", "maint" or "calm"), htmx polls it, and look.js badges the
// favicon from it.

import { current as look, favicon } from "./look.js";

function tank() {
  return document.getElementById("aquarium");
}

// In plain, a page fetches the sea once (for the favicon) and skips the
// polls after; switching to fish fetches it at once and the polls resume.
document.body.addEventListener("htmx:beforeRequest", (event) => {
  const source = event.detail.elt;
  if (source && source.id === "fish-mood" && look() === "plain" && source.dataset.sea !== "unknown") {
    event.preventDefault();
  }
});

document.addEventListener("uf:look", (event) => {
  const source = document.getElementById("fish-mood");
  if (event.detail.look === "fish" && source && source.hasAttribute("hx-get")) {
    window.htmx?.trigger(source, "refresh-mood");
  }
});

// Nobody reads a hidden tab's table, so its polls ask for the sea alone
// (a few hundred bytes) to keep the favicon's badge right, and the table
// catches up when the tab is shown. The sea is a background request, so a
// dashboard left hidden past the idle limit signs out.
let stale = false;

async function badge() {
  const response = await fetch("/fragments/mood", { headers: { "HX-Request": "true", "HX-Current-URL": location.href } });
  // Signed out: say so, or the tab would look calm through an outage.
  const login = response.headers.get("HX-Redirect");
  if (login) {
    location.assign(login);
    return;
  }
  if (!response.ok) {
    return;
  }
  const sea = /data-sea="(\w+)"/.exec(await response.text());
  // Shown meanwhile: the table's own refresh knows better.
  if (sea && document.hidden) {
    favicon(look(), sea[1] === "down");
  }
}

document.body.addEventListener("htmx:beforeRequest", (event) => {
  const source = event.detail.elt;
  if (document.hidden && source?.id === "monitor-table") {
    event.preventDefault();
    stale = true;
    badge().catch(() => {}); // Offline: the next poll tries again.
  }
});

document.addEventListener("visibilitychange", () => {
  const table = document.getElementById("monitor-table");
  if (!document.hidden && stale && table) {
    stale = false;
    window.htmx?.ajax("GET", table.getAttribute("hx-get"), { source: table, target: table, swap: "outerHTML" });
  }
});

function pause() {
  tank()?.classList.toggle("is-paused", document.hidden);
}

document.addEventListener("visibilitychange", pause);
pause(); // A page opened in a background tab starts paused.
