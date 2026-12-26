// Public status pages: the theme toggle, times in the reader's own zone,
// a page left open that keeps up, and the squares by keyboard. The page
// says everything without any of it.
import "./theme.js";
import { refresh } from "./time.js";

/* Keeping up: every minute the page is fetched again, and what differs is
   changed in place. Nothing is swapped whole, so focus, folds and a text
   selection stay, and the banner is read out only when its words change. */

const EVERY = 60000;
// Set by whoever is looking, so a newer copy leaves them.
const THEIRS = ["open", "tabindex"];

let asked = Date.now();

/** Makes `now` say what `next` says, and returns what is there after it. */
function sync(now, next) {
  if (now.nodeType !== next.nodeType || now.nodeName !== next.nodeName) {
    now.replaceWith(next);
    return next;
  }
  if (now.nodeType !== Node.ELEMENT_NODE) {
    if (now.data !== next.data) {
      now.data = next.data;
    }
    return now;
  }
  const names = new Set([...now.getAttributeNames(), ...next.getAttributeNames()]);
  THEIRS.forEach((name) => names.delete(name));
  names.forEach((name) => {
    const value = next.getAttribute(name);
    if (value === null) {
      now.removeAttribute(name);
    } else if (value !== now.getAttribute(name)) {
      now.setAttribute(name, value);
    }
  });
  const had = [...now.childNodes];
  const will = [...next.childNodes];
  will.forEach((child, i) => (had[i] ? sync(had[i], child) : now.append(child)));
  had.slice(will.length).forEach((child) => child.remove());
  return now;
}

/** The same for #live. Its parts come and go, so each is found by name. */
function syncParts(live, fresh) {
  const had = new Map([...live.children].map((part) => [part.dataset.part, part]));
  let last = null;
  [...fresh.children].forEach((part) => {
    const now = had.get(part.dataset.part);
    had.delete(part.dataset.part);
    if (now) {
      last = sync(now, part);
    } else {
      live.insertBefore(part, last ? last.nextSibling : live.firstChild);
      last = part;
    }
  });
  had.forEach((part) => part.remove());
}

/** Email updates can be turned on or off meanwhile. What is there in both
    stays as it is, with an address half typed. */
function syncSubscribe(next) {
  [
    ['.sp-tools > a[href="#subscribe"]', (link) => document.querySelector(".sp-tools").prepend(link)],
    ["#subscribe", (form) => document.querySelector(".sp-foot").before(form)],
  ].forEach(([selector, add]) => {
    const now = document.querySelector(selector);
    const fresh = next.querySelector(selector);
    if (now && !fresh) {
      now.remove();
    } else if (fresh && !now) {
      add(fresh);
    }
  });
}

const builtAt = (root) => Date.parse(root.querySelector(".sp-updated time")?.getAttribute("datetime"));

async function update() {
  asked = Date.now();
  const response = await fetch(location.pathname + location.search);
  if (!response.ok) {
    return;
  }
  const next = new DOMParser().parseFromString(await response.text(), "text/html");
  const fresh = next.getElementById("live");
  // A slow answer or a cache can be older than what is shown already.
  if (!fresh || !(builtAt(next) >= builtAt(document))) {
    return;
  }
  refresh(next); // Its times in the reader's zone too, or all would differ.
  syncParts(document.getElementById("live"), fresh);
  syncSubscribe(next);
  // Last, so the time never speaks for anything older than itself.
  sync(document.querySelector(".sp-updated"), next.querySelector(".sp-updated"));
}

function due() {
  if (!document.hidden && Date.now() - asked >= EVERY) {
    update().catch(() => {}); // Offline: "Updated" says how old it is.
  }
}

// The pages a link in an email opens have nothing to keep up with.
if (document.getElementById("live")) {
  setInterval(due, 5000);
  document.addEventListener("visibilitychange", due);
}

/* The squares: each row is one stop for Tab, at its newest, and the arrow
   keys go along it. Escape puts the words over a square away. */

const squareAt = (event) => (event.target instanceof Element ? event.target.closest(".squares > li") : null);
const quiet = (on) => document.body.toggleAttribute("data-quiet", on);

document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") {
    quiet(true);
    return;
  }
  const square = squareAt(event);
  if (!square || event.altKey || event.ctrlKey || event.metaKey) {
    return;
  }
  const to = {
    ArrowLeft: square.previousElementSibling,
    ArrowRight: square.nextElementSibling,
    Home: square.parentElement.firstElementChild,
    End: square.parentElement.lastElementChild,
  }[event.key];
  if (to === undefined) {
    return;
  }
  event.preventDefault();
  if (to) {
    square.tabIndex = -1;
    to.tabIndex = 0;
    to.focus();
  }
});

["focusin", "pointerover"].forEach((type) => {
  document.addEventListener(type, (event) => {
    if (squareAt(event)) {
      quiet(false);
    }
  });
});
