// The aquarium at the foot of signed-in pages (fish look only; plain hides
// it with CSS, and reduced motion keeps the boat and gulls still). It is
// decoration: aria-hidden, never clickable, and paused while the tab is
// hidden.
//
// The account's sea needs no script: the server renders it on #fish-mood
// ("down", "maint" or "calm"), htmx polls it, and look.js badges the
// favicon from it.

import { current as look } from "./look.js";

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

function pause() {
  tank()?.classList.toggle("is-paused", document.hidden);
}

document.addEventListener("visibilitychange", pause);
pause(); // A page opened in a background tab starts paused.
