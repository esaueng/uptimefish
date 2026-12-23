// Public status pages: the theme toggle, times in the reader's own zone,
// and a page left open that keeps up. The page says everything without any
// of it.
import "./theme.js";
import { refresh } from "./time.js";

const EVERY = 60000;

let shown = null; // The part last shown, as the server sent it.
let asked = Date.now();

const parse = (text) => new DOMParser().parseFromString(text, "text/html");

async function update() {
  asked = Date.now();
  const response = await fetch(location.pathname + location.search);
  if (!response.ok) {
    return;
  }
  const next = parse(await response.text());
  const fresh = next.getElementById("live");
  const live = document.getElementById("live");
  if (!fresh || !live) {
    return;
  }
  const time = document.querySelector(".sp-updated");
  time.replaceWith(document.importNode(next.querySelector(".sp-updated"), true));
  const html = fresh.innerHTML;
  // Nothing new, or someone is on something in it: leave it be.
  if (html !== shown && !live.contains(document.activeElement)) {
    const folds = [...live.querySelectorAll("details")].map((fold) => fold.open);
    live.replaceChildren(...document.importNode(fresh, true).childNodes);
    // What was folded or opened stays so, while the parts still match.
    const now = [...live.querySelectorAll("details")];
    if (now.length === folds.length) {
      now.forEach((fold, i) => {
        fold.open = folds[i];
      });
    }
    shown = html;
  }
  refresh();
}

function due() {
  if (!document.hidden && Date.now() - asked >= EVERY) {
    update().catch(() => {}); // Offline: "Updated" says how old it is.
  }
}

setInterval(due, 5000);
document.addEventListener("visibilitychange", due);
