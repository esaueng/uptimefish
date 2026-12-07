// Drop-down menus are <details> elements, so they open and close with the
// keyboard without script. This adds what <details> lacks: one open at a
// time, closing on an outside click or Escape, and focus back on the
// toggle after Escape.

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
