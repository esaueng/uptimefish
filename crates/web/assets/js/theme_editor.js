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
// What each brand colour or mood changed, newest last, to undo one by one.
let steps = [];
// The brand colour, its mood and its three pictures as last filled in.
let applied = null;
// Bumped when a brand colour is settled on, so that all the colours passed
// while dragging through a picker, or typing a code, are one step.
let picking = 0;
// The value of `picking` when the brand colour last moved.
let moved = 0;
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
        line.textContent = field.matches(".colour") ? `${input.name.startsWith("dark.") ? "Dark" : "Light"}: ${text}` : text;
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
  ["name", "brand", "mood", "started_from", "replaces"].forEach((name) => query.delete(name));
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
  nameIt(form);
  clearTimeout(timer);
  // Colour pickers fire many input events while dragging: wait for a pause.
  timer = setTimeout(() => preview(form, mine, fade), wait);
}

/** A ready-made theme that is changed is not that theme any more, and gets a
 *  name of its own unless it has one. */
function nameIt(form) {
  const { readyMade, ownName } = form.dataset;
  const name = form.elements.name;
  if (readyMade && name.value.trim() === readyMade) {
    name.value = ownName;
  }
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

function moodCards() {
  return document.getElementById("theme-moods");
}

/** The brand colour on the page, its mood and its three pictures. */
function brand(form) {
  return {
    colour: form.elements.brand.value,
    mood: form.querySelector('input[name="mood"]:checked')?.value,
    cards: moodCards().innerHTML,
  };
}

/** Fills in both palettes from the chosen mood of the brand colour. Changes
 *  with the same `pick` are undone together. */
function applyMood(form, pick) {
  const mood = form.querySelector('input[name="mood"]:checked');
  if (!mood) {
    return;
  }
  const filled = JSON.parse(mood.dataset.palettes);
  const last = steps.at(-1);
  if (last && last.pick === pick) {
    last.filled = filled;
  } else {
    steps.push({ pick, filled, before: colours(form), brand: applied });
  }
  fill(form, filled);
  form.elements.dark.checked = true;
  form.elements.light.checked = true;
  applied = brand(form);
  document.getElementById("undo-colours").hidden = false;
  schedule(form, { fade: true, wait: 0 });
}

/** Takes back the last brand colour or mood. A colour changed by hand since
 *  then stays. */
function undoColours(form) {
  const step = steps.pop();
  if (!step) {
    return;
  }
  const now = colours(form).all;
  fill(form, Object.fromEntries(Object.entries(step.before.all).filter(([name]) => now[name] === step.filled[name])));
  form.elements.dark.checked = step.before.dark;
  form.elements.light.checked = step.before.light;
  applied = step.brand;
  form.elements.brand.value = applied.colour;
  showCode(form.elements.brand);
  moodCards().innerHTML = applied.cards;
  form.querySelectorAll('input[name="mood"]').forEach((radio) => {
    radio.checked = radio.value === applied.mood;
  });
  if (steps.length === 0) {
    document.getElementById("undo-colours").hidden = true;
    form.elements.brand.focus();
  }
  schedule(form, { fade: true, wait: 0, said: "The colours are back as they were. " });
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
  if (event.type === "change" && (target.id === "f-brand" || target.dataset.hexFor === "f-brand")) {
    picking += 1;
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
    if (event.type === "change" && form.elements.brand.value !== applied.colour) {
      // The cards still show the last brand colour: ask for the new one's,
      // with this mood ticked. Used when they come, as below.
      moved = picking;
      moodCards().dispatchEvent(new Event("moods"));
    } else if (event.type === "change") {
      picking += 1;
      applyMood(form, picking);
      picking += 1;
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
    if (event.type === "input") {
      moved = picking;
    }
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

// Moods for a colour the picker has left, or that was undone meanwhile, come
// too late to be used.
document.addEventListener("htmx:beforeSwap", (event) => {
  const form = studio();
  if (event.detail.target?.id === "theme-moods" && form) {
    const colour = form.elements.brand.value;
    event.detail.shouldSwap &&= colour !== applied.colour && event.detail.requestConfig.parameters.brand === colour;
  }
});
document.addEventListener("htmx:afterSwap", (event) => {
  if (event.detail.target?.id === "theme-moods" && studio()) {
    applyMood(studio(), moved);
  }
});

// Leaving with changes asks first. A saved theme is left without asking, but
// only once the server says it is saved: until then, if it never answers, or
// if it asks for a login instead, the changes are still only here.
document.addEventListener("htmx:beforeOnLoad", (event) => {
  const form = studio();
  const next = event.detail.xhr.getResponseHeader("HX-Redirect");
  if (form && event.detail.elt === form && next && new URL(next, location.href).pathname === new URL(form.getAttribute("action"), location.href).pathname) {
    unsaved = false;
  }
});
// Opening JSON puts another draft in the place of this one.
document.addEventListener("htmx:confirm", (event) => {
  if (unsaved && event.target.querySelector?.("#f-json") && !window.confirm("Open this theme in place of the one you are making? Your changes to it are not saved.")) {
    event.preventDefault();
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
  steps = [];
  applied = brand(form);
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
