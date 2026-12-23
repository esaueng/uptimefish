// Previewing a theme on the page itself. The account's theme is one
// stylesheet, link#theme-pack, so showing another is pointing the page at
// another. Nothing is saved until the form is sent.
//
// This file has the gallery in Settings, Appearance; the theme studio
// (theme_editor.js) uses showTheme too.

// Only the newest request may change the page.
let asked = 0;

/** Swaps the page's colours, fading where the browser can. */
function paint(change, fade) {
  const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
  if (fade && !still && document.startViewTransition) {
    document.startViewTransition(change);
  } else {
    change();
  }
}

/**
 * Shows the theme stylesheet at `href`, or the Fish theme for "". The page
 * keeps the one it has until the new one is ready, so it never flashes.
 * Resolves to whether it is shown: the server refuses a theme that fails its
 * checks. Resolves to null when a newer call took over.
 */
export function showTheme(href, { fade = false } = {}) {
  const mine = ++asked;
  const shown = document.getElementById("theme-pack");
  if ((shown?.getAttribute("href") ?? "") === href) {
    return Promise.resolve(true);
  }
  if (!href) {
    paint(() => document.getElementById("theme-pack")?.remove(), fade);
    return Promise.resolve(true);
  }
  return new Promise((done) => {
    const link = document.createElement("link");
    link.rel = "stylesheet";
    link.href = href;
    // Loads without applying.
    link.media = "not all";
    link.addEventListener("load", () => {
      if (mine !== asked) {
        link.remove();
        done(null);
        return;
      }
      paint(() => {
        document.getElementById("theme-pack")?.remove();
        link.id = "theme-pack";
        link.media = "all";
      }, fade);
      done(true);
    });
    link.addEventListener("error", () => {
      link.remove();
      done(mine === asked ? false : null);
    });
    document.head.append(link);
  });
}

function gallery() {
  return document.getElementById("theme-gallery");
}

/** Shows the ticked theme, and the bar that saves it if it is not in use. */
function previewTicked(form) {
  const radio = form.querySelector('input[name="theme"]:checked');
  const bar = document.getElementById("theme-preview-bar");
  if (!radio || !bar) {
    return;
  }
  showTheme(radio.dataset.css, { fade: true });
  const words = document.getElementById("theme-preview-name");
  bar.hidden = "inUse" in radio.dataset;
  if (bar.hidden) {
    words.replaceChildren();
    return;
  }
  const name = document.createElement("b");
  name.textContent = radio.dataset.name;
  words.replaceChildren("Previewing ", name);
  document.getElementById("theme-preview-studio").setAttribute("href", radio.dataset.studio);
  const remove = document.getElementById("theme-preview-delete");
  remove.setAttribute("href", radio.dataset.delete);
  remove.hidden = !radio.dataset.delete;
}

/** Back to the theme in use, with focus on its card. */
function cancel(form) {
  const radio = form.querySelector('input[name="theme"][data-in-use]');
  if (!radio) {
    return false;
  }
  radio.checked = true;
  previewTicked(form);
  radio.focus({ preventScroll: true });
  return true;
}

document.addEventListener("change", (event) => {
  if (event.target.name === "theme" && event.target.form === gallery() && gallery()) {
    previewTicked(event.target.form);
  }
});

document.addEventListener("click", (event) => {
  const link = event.target.closest?.("[data-preview-cancel]");
  if (link && cancel(link.closest("form"))) {
    event.preventDefault();
  }
});

document.addEventListener("keydown", (event) => {
  const form = gallery();
  if (event.key === "Escape" && form?.contains(event.target) && !document.getElementById("theme-preview-bar").hidden) {
    cancel(form);
  }
});

// A choice that is refused brings the page again, but htmx keeps its head,
// and with it the preview: back to the theme in use.
let shownGallery = gallery();
document.addEventListener("htmx:afterSettle", () => {
  const form = gallery();
  if (form && form !== shownGallery) {
    shownGallery = form;
    showTheme(form.dataset.themeCss || "");
  }
});
