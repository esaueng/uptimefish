// Drop-down menus are <details> elements, so they open and close with the
// keyboard without script. This adds what <details> lacks: one open at a
// time, closing on an outside click, on Escape or when the focus moves on,
// and focus back on the toggle after Escape.

function openMenus() {
  return document.querySelectorAll("details.menu[open], details.dropdown[open]");
}

document.addEventListener(
  "toggle",
  (event) => {
    const opened = event.target;
    if (!(opened instanceof HTMLDetailsElement) || !opened.open) {
      return;
    }
    if (!opened.matches("details.menu, details.dropdown")) {
      return;
    }
    openMenus().forEach((menu) => {
      if (menu !== opened && !menu.contains(opened)) {
        menu.open = false;
      }
    });
  },
  true,
);

document.addEventListener("click", (event) => {
  openMenus().forEach((menu) => {
    if (!menu.contains(event.target)) {
      menu.open = false;
    }
  });
});

// Tabbed out of, a menu would cover what has the focus next. Focus that goes
// nowhere (another window, a control that was replaced) closes nothing, and
// nor does a click on the menu's own text, which moves it to <main>.
document.addEventListener("focusout", (event) => {
  const menu = event.target instanceof Element ? event.target.closest("details.menu, details.dropdown") : null;
  const next = event.relatedTarget;
  if (menu?.open && next && !menu.contains(next) && !next.contains(menu)) {
    menu.open = false;
  }
});

document.addEventListener("keydown", (event) => {
  if (event.key !== "Escape") {
    return;
  }
  openMenus().forEach((menu) => {
    const hadFocus = menu.contains(document.activeElement);
    menu.open = false;
    if (hadFocus) {
      menu.querySelector("summary")?.focus();
    }
  });
});

// Radio groups made of buttons (the account menu's Theme) follow
// the ARIA radio-group pattern: one tab stop, on the checked radio, and the
// arrow keys (or Home and End) move to the next radio and choose it.

const RADIO = '[role="radiogroup"] [role="radio"]';

function rove(group) {
  const radios = [...group.querySelectorAll('[role="radio"]')];
  const checked = radios.find((radio) => radio.getAttribute("aria-checked") === "true") || radios[0];
  radios.forEach((radio) => {
    radio.tabIndex = radio === checked ? 0 : -1;
  });
}

function roveAll() {
  document.querySelectorAll('[role="radiogroup"]').forEach(rove);
}

const STEPS = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 };

document.addEventListener("keydown", (event) => {
  const radio = event.target instanceof Element ? event.target.closest(RADIO) : null;
  if (!radio) {
    return;
  }
  const radios = [...radio.closest('[role="radiogroup"]').querySelectorAll('[role="radio"]')];
  const at = radios.indexOf(radio);
  let next;
  if (event.key in STEPS) {
    next = radios[(at + STEPS[event.key] + radios.length) % radios.length];
  } else if (event.key === "Home") {
    next = radios[0];
  } else if (event.key === "End") {
    next = radios[radios.length - 1];
  } else {
    return;
  }
  event.preventDefault();
  next.focus();
  next.click();
});

// theme.js sets aria-checked; keep the tab stop on it.
new MutationObserver(roveAll).observe(document.body, {
  subtree: true,
  attributes: true,
  attributeFilter: ["aria-checked"],
});
roveAll();
