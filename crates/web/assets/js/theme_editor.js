// The theme studio's live side. As its fields change, the page's theme
// stylesheet (link#theme-pack) is pointed at a preview of the draft, so the
// page shows the colours, fonts and corners before they are saved.
//
// The server previews only a draft that passes the checks, and answers 422
// for one that does not: its colours could hide the messages that say what
// is wrong. Then the page keeps the last preview that passed, each problem
// is shown at its field, and "Fix contrast for me" is offered.
//
// The rest saves work: a brand colour fills in every other, a colour can be
// typed as well as picked, and leaving with changes asks first.
import { showTheme } from "./appearance.js";

let timer = 0;
// Bumped by every edit and every replaced form, so only the newest
// check may change the page.
let generation = 0;
// What "Fix contrast for me" would set, by field.
let fixes = {};
// The colours before a brand colour filled them in.
let before = null;
// What the last fix did, said until the next edit.
let done = "";
let unsaved = false;

function studio() {
  return document.getElementById("theme-editor");
}

function say(text) {
  const status = document.getElementById("theme-preview-status");
  if (status && status.textContent !== text) {
    status.textContent = text;
  }
}

function offerFix(offer) {
  const button = document.getElementById("fix-contrast");
  if (button) {
    button.hidden = !offer;
  }
}

/** Marks each field that has a problem and says what it is under it. */
function mark(form, problems) {
  form.querySelectorAll('.field [name]:not([name="name"])').forEach((input) => {
    const field = input.closest(".field");
    const id = "e-" + input.name;
    const said = document.getElementById(id);
    const words = problems[input.name];
    field.classList.toggle("has-error", Boolean(words));
    if (!words) {
      said?.remove();
      if (input.getAttribute("aria-invalid")) {
        input.removeAttribute("aria-invalid");
        input.removeAttribute("aria-describedby");
      }
      return;
    }
    input.setAttribute("aria-invalid", "true");
    input.setAttribute("aria-describedby", id);
    const box = said ?? document.createElement("div");
    box.id = id;
    box.className = "error";
    box.replaceChildren(
      ...words.map((text) => {
        const line = document.createElement("p");
        line.textContent = text;
        return line;
      }),
    );
    if (!said) {
      field.append(box);
    }
  });
}

/** Asks what is wrong with a draft the server would not preview. */
async function explain(form, query, mine) {
  let answer;
  try {
    const response = await fetch(`${form.dataset.check}?${query}`, { credentials: "same-origin" });
    answer = await response.json();
  } catch {
    return;
  }
  if (mine !== generation) {
    return;
  }
  mark(form, answer.problems);
  fixes = answer.fixes;
  const hard = Object.keys(fixes).length > 0;
  offerFix(hard);
  say(hard ? "Some colours are hard to read, so the page has not changed." : "Something needs correcting, so the page has not changed.");
}

async function preview(form, mine, fade) {
  const query = new URLSearchParams(new FormData(form));
  // Not part of the theme.
  ["name", "brand", "mood"].forEach((name) => query.delete(name));
  const shown = await showTheme(`${form.dataset.preview}?${query}`, { fade });
  if (mine !== generation || shown === null) {
    return;
  }
  if (!shown) {
    await explain(form, query, mine);
    return;
  }
  mark(form, {});
  fixes = {};
  offerFix(false);
  say(`${done}Not saved yet.`);
}

function schedule(form, { fade = false, wait = 150, said = "" } = {}) {
  generation += 1;
  const mine = generation;
  unsaved = true;
  done = said;
  clearTimeout(timer);
  // Colour pickers fire many input events while dragging: wait for a pause.
  timer = setTimeout(() => preview(form, mine, fade), wait);
}

/** Sets colour fields by name, with the codes beside them. */
function fill(form, colours) {
  Object.entries(colours).forEach(([name, value]) => {
    const input = form.elements[name];
    if (input) {
      input.value = value;
      showCode(input);
    }
  });
}

function colours(form) {
  const all = {};
  form.querySelectorAll('.colour input[type="color"]').forEach((input) => {
    all[input.name] = input.value;
  });
  return { all, dark: form.elements.dark.checked, light: form.elements.light.checked };
}

function codeOf(input) {
  return document.querySelector(`[data-hex-for="${CSS.escape(input.id)}"]`);
}

function showCode(input) {
  const code = codeOf(input);
  if (code) {
    code.value = input.value;
    code.removeAttribute("aria-invalid");
  }
}

/** Reads a typed colour: #rrggbb or #rgb, with or without the #. */
function readCode(text) {
  const hex = text.trim().replace(/^#/, "").toLowerCase();
  if (/^[0-9a-f]{6}$/.test(hex)) {
    return "#" + hex;
  }
  return /^[0-9a-f]{3}$/.test(hex) ? "#" + [...hex].map((digit) => digit + digit).join("") : null;
}

/** Fills in both palettes from the chosen mood of the brand colour. */
function applyMood(form) {
  const mood = form.querySelector('input[name="mood"]:checked');
  if (!mood) {
    return;
  }
  before ??= colours(form);
  fill(form, JSON.parse(mood.dataset.palettes));
  form.elements.dark.checked = true;
  form.elements.light.checked = true;
  document.getElementById("undo-colours").hidden = false;
  schedule(form, { fade: true, wait: 0 });
}

function undoColours(form) {
  if (!before) {
    return;
  }
  fill(form, before.all);
  form.elements.dark.checked = before.dark;
  form.elements.light.checked = before.light;
  before = null;
  document.getElementById("undo-colours").hidden = true;
  form.querySelectorAll('input[name="mood"]').forEach((radio) => {
    radio.checked = false;
  });
  document.getElementById("f-brand").focus();
  schedule(form, { fade: true, wait: 0 });
}

function markCorners(form) {
  const radius = form.elements.radius.value.trim();
  form.querySelectorAll("[data-radius]").forEach((button) => {
    button.setAttribute("aria-pressed", String(button.dataset.radius === radius));
  });
}

function changed(event) {
  const target = event.target;
  const form = target.closest?.("#theme-editor");
  if (!form) {
    return;
  }
  if (target.matches("[data-hex-for]")) {
    const colour = readCode(target.value);
    const input = document.getElementById(target.dataset.hexFor);
    if (event.type === "change") {
      // Left as it is: back to the colour in use rather than half a code.
      target.value = colour ?? input.value;
    } else if (colour && colour !== input.value) {
      input.value = colour;
      input.dispatchEvent(new Event("input", { bubbles: true }));
    }
    return;
  }
  if (target.name === "mood") {
    if (event.type === "change") {
      applyMood(form);
    }
    return;
  }
  if (target.type === "color") {
    const code = codeOf(target);
    if (code !== document.activeElement) {
      showCode(target);
    }
  }
  if (target.id === "f-brand") {
    // htmx fetches its moods; applyMood follows.
    return;
  }
  if (target.closest(".colour")) {
    // Changing one of a scheme's colours means wanting to use them.
    form.elements[target.name.split(".")[0]].checked = true;
  }
  if (target.name === "radius") {
    markCorners(form);
  }
  if (target.name === "name") {
    unsaved = true;
    return;
  }
  schedule(form);
}

document.addEventListener("input", changed);
document.addEventListener("change", changed);

document.addEventListener("click", (event) => {
  const button = event.target.closest?.("#theme-editor button");
  if (!button) {
    return;
  }
  const form = button.form;
  if ("radius" in button.dataset) {
    form.elements.radius.value = button.dataset.radius;
    markCorners(form);
    schedule(form, { fade: true, wait: 0 });
  } else if (button.dataset.sample) {
    const page = document.getElementById("theme-sample");
    page.classList.toggle("scheme-dark", button.dataset.sample === "dark");
    page.classList.toggle("scheme-light", button.dataset.sample === "light");
    form.querySelectorAll("[data-sample]").forEach((other) => {
      other.setAttribute("aria-pressed", String(other === button));
    });
  } else if (button.id === "undo-colours") {
    undoColours(form);
  } else if (button.id === "fix-contrast" && Object.keys(fixes).length > 0) {
    // Without the answer at hand the button sends the form, and the server
    // does the same.
    event.preventDefault();
    const count = Object.keys(fixes).length;
    fill(form, fixes);
    form.querySelector('.theme-bar .primary[type="submit"]').focus({ preventScroll: true });
    const said = count === 1 ? "Moved 1 colour until it reads well. " : `Moved ${count} colours until they read well. `;
    schedule(form, { wait: 0, said });
  }
});

document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id === "theme-moods" && studio()) {
    applyMood(studio());
  }
});

// Leaving with changes asks first; saving or opening pasted JSON does not.
document.addEventListener("submit", (event) => {
  if (studio() && (event.target === studio() || event.target.querySelector("#f-json"))) {
    unsaved = false;
  }
});
window.addEventListener("beforeunload", (event) => {
  if (unsaved && studio()) {
    event.preventDefault();
  }
});

// The studio's form the page shows. Other swaps settle too, such as the
// aquarium's poll, and must leave the preview alone.
let shownForm = document.getElementById("theme-editor");

/** A form that comes from the server with its problems already marked. */
function open(form) {
  unsaved = "unsaved" in form.dataset;
  before = null;
  fixes = {};
  // The sample starts in the scheme the page is in.
  const light = document.documentElement.dataset.theme !== "dark" && (document.documentElement.dataset.theme === "light" || matchMedia("(prefers-color-scheme: light)").matches);
  form.querySelector(`[data-sample="${light ? "light" : "dark"}"]`).click();
}
if (shownForm) {
  open(shownForm);
}

// A save that comes back with problems replaces the form, but htmx keeps
// the page's head. Show the stylesheet the server chose for the new page,
// as a full load would: the draft's preview when it passes, otherwise the
// saved theme, or none.
document.addEventListener("htmx:afterSettle", () => {
  const form = document.getElementById("theme-editor");
  if (!form || form === shownForm) {
    return;
  }
  shownForm = form;
  // Drop any check still on its way for the old form.
  generation += 1;
  clearTimeout(timer);
  open(form);
  showTheme(form.dataset.themeCss || "");
});
