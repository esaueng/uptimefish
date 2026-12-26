// The state of the sea, shown in the favicon, and rest for the scenery (see
// "Motion" in app.css) while the tab is hidden. The scenery is decoration:
// aria-hidden, never clickable, and still for prefers-reduced-motion.
//
// The account's sea needs no script: the server renders it on #fish-mood
// ("down", "maint" or "calm") and htmx polls it. This badges the favicon
// from it.

/** Shows the favicon with or without its down badge. */
function favicon(down) {
  const link = document.querySelector("link[rel=icon]");
  if (link) {
    link.href = link.href.replace(/favicon[a-z-]*\.svg$/, down ? "favicon-down.svg" : "favicon.svg");
  }
}

// The favicon follows the polls: on the dashboard, #monitor-table says
// whether any monitor is down (data-down), whatever the filter shows;
// elsewhere the aquarium's #fish-mood says so once it has loaded.
document.addEventListener("htmx:afterSettle", () => {
  const table = document.getElementById("monitor-table");
  if (table && table.dataset.down) {
    favicon(table.dataset.down === "true");
    return;
  }
  const mood = document.getElementById("fish-mood");
  if (mood && mood.dataset.sea && mood.dataset.sea !== "unknown") {
    favicon(mood.dataset.sea === "down");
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
    favicon(sea[1] === "down");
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
  document.documentElement.classList.toggle("tab-hidden", document.hidden);
}

document.addEventListener("visibilitychange", pause);
pause(); // A page opened in a background tab starts paused.
