// The aquarium at the foot of signed-in pages (fish look only; plain hides
// it with CSS, and reduced motion keeps the fish still). It is decoration:
// aria-hidden, never clickable, and paused while the tab is hidden.
//
// The fish's mood needs no script: the server renders the account's sea on
// #fish-mood ("down", "maint" or "calm"), htmx polls it, and CSS reads it.
//
// Also: the palette's "Feed the fish" command. The fish rests under the
// boat; only the boat and the gulls move.

import { current as look } from "./look.js";

const reduced = window.matchMedia("(prefers-reduced-motion: reduce)");

function tank() {
  return document.getElementById("aquarium");
}

/** The fish's mood: the account's sea, or "unknown" before it loads. */
function mood() {
  return document.getElementById("fish-mood")?.dataset.sea || "unknown";
}

// The mood polls only feed the fish: in plain, a page fetches the mood once
// (for the favicon) and skips the polls after; switching to fish fetches it
// at once and the polls resume.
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

// "Feed the fish": a pellet sinks to the resting fish's mouth and is gone.
function feed() {
  const aquarium = tank();
  const fish = aquarium?.querySelector(".fish-track");
  if (!fish || look() === "plain" || reduced.matches || mood() === "down" || aquarium.querySelector(".pellet")) {
    return;
  }
  const box = aquarium.getBoundingClientRect();
  const at = fish.getBoundingClientRect();
  const pellet = document.createElement("span");
  pellet.className = "pellet";
  // The doodle (120 by 84) faces right, its mouth at about (104, 46). The
  // pellet is 6px wide and starts 12px from the top.
  pellet.style.left = Math.round(at.left - box.left + at.width * (104 / 120) - 3) + "px";
  pellet.style.setProperty("--sink", Math.max(0, Math.round(at.top - box.top + at.height * (46 / 84) - 15)) + "px");
  aquarium.appendChild(pellet);
  const eaten = () => pellet.remove();
  pellet.addEventListener("animationend", eaten, { once: true });
  setTimeout(eaten, 2000); // In case the animation never runs.
}

document.addEventListener("click", (event) => {
  if (event.target.closest("[data-feed-fish]")) {
    event.preventDefault();
    document.getElementById("palette")?.close();
    feed();
  }
});

