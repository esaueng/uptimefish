// The aquarium at the foot of signed-in pages (fish look only; plain hides
// it with CSS, and reduced motion keeps the fish still). It is decoration:
// aria-hidden, never clickable, and paused while the tab is hidden.
//
// The fish's mood needs no script: the server renders the account's sea on
// #fish-mood ("down", "maint" or "calm"), htmx polls it, and CSS reads it.
//
// Also: a bubble burst on a dashboard row that recovers, and the palette's
// "Feed the fish" command. The fish always faces the way it swims; feeding
// never turns it.

import { current as look } from "./look.js";

const reduced = window.matchMedia("(prefers-reduced-motion: reduce)");

function tank() {
  return document.getElementById("aquarium");
}

/** The fish's mood: the account's sea, or "unknown" before it loads. */
function mood() {
  return document.getElementById("fish-mood")?.dataset.sea || "unknown";
}

/** Statuses of the dashboard's rows, by monitor link. */
function statuses() {
  const found = new Map();
  document.querySelectorAll("#monitor-table .mon-row").forEach((row) => {
    const link = row.querySelector(".row-link");
    const dot = row.querySelector(".dot");
    if (link && dot) {
      found.set(link.getAttribute("href"), dot.classList.contains("dot-down") ? "down" : "other");
    }
  });
  return found;
}

let before = new Map();

document.body.addEventListener("htmx:beforeSwap", (event) => {
  if (event.detail.target && event.detail.target.id === "monitor-table") {
    before = statuses();
  }
});

document.body.addEventListener("htmx:afterSettle", () => {
  if (!before.size) {
    return;
  }
  document.querySelectorAll("#monitor-table .mon-row").forEach((row) => {
    const link = row.querySelector(".row-link");
    const dot = row.querySelector(".dot-up");
    const cell = row.querySelector(".cell");
    if (link && dot && cell && before.get(link.getAttribute("href")) === "down") {
      cell.classList.add("recovered");
      cell.addEventListener("animationend", () => cell.classList.remove("recovered"), { once: true });
    }
  });
  before = new Map();
});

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

/** Seconds in a CSS time such as "18s" or "1800ms". */
function seconds(value) {
  const n = parseFloat(value);
  return value.trim().endsWith("ms") ? n / 1000 : n;
}

// "Feed the fish": a pellet sinks ahead of the fish, which speeds up to it
// and then carries on its way from there.
function feed() {
  const aquarium = tank();
  const track = aquarium?.querySelector(".fish-track");
  if (!track || look() === "plain" || reduced.matches || mood() === "down" || track.classList.contains("is-feeding")) {
    return;
  }
  const width = aquarium.clientWidth;
  const fish = track.offsetWidth;
  const from = new DOMMatrixReadOnly(getComputedStyle(track).transform).m41;
  const room = width - 24 - (from + fish);
  if (from < 0 || room < 40) {
    return; // Just arriving or about to leave: no room ahead to feed it.
  }
  const to = from + Math.round(room * (0.4 + Math.random() * 0.5));
  const pellet = document.createElement("span");
  pellet.className = "pellet";
  pellet.style.left = Math.round(to + fish * 0.9) + "px";
  aquarium.appendChild(pellet);

  // The travel keyframes run linearly from just off the left edge (0%) to
  // just off the right (84%); resume them at the spot the fish reaches.
  const start = -fish - 24;
  const end = width + 20;
  const cycle = seconds(getComputedStyle(aquarium).getPropertyValue("--fish-cycle") || "18s");
  const phase = (((to - start) / (end - start)) * 0.84 * cycle).toFixed(2);

  track.style.animation = "none";
  track.style.transform = `translateX(${from}px)`;
  requestAnimationFrame(() => {
    track.classList.add("is-feeding");
    track.style.transform = `translateX(${to}px)`;
  });
  let done = false;
  const finish = () => {
    if (done) {
      return;
    }
    done = true;
    track.style.setProperty("--fish-phase", `-${phase}s`);
    track.classList.remove("is-feeding");
    track.style.removeProperty("animation");
    track.style.removeProperty("transform");
    setTimeout(() => pellet.remove(), 300);
  };
  track.addEventListener("transitionend", finish, { once: true });
  setTimeout(finish, 2000); // In case the transition never runs.
}

document.addEventListener("click", (event) => {
  if (event.target.closest("[data-feed-fish]")) {
    event.preventDefault();
    document.getElementById("palette")?.close();
    feed();
  }
});

