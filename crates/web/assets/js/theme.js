// The theme toggle: light, dark or the system's, remembered for a year in
// the uf_theme cookie, which the server and theme-init.js read back.
//
// [data-theme-set="light|dark|system"] buttons choose one;
// [data-theme-toggle] switches between light and dark.
//
// [data-still-switch] keeps the scenery from moving, in the uf_still cookie,
// which the server reads back.

const root = document.documentElement;
const prefersLight = window.matchMedia("(prefers-color-scheme: light)");

/** The chosen theme: "light", "dark" or "system". */
export function chosen() {
  return root.getAttribute("data-theme") || "system";
}

/** The theme in effect: "light" or "dark". Dark unless light is preferred. */
export function effective() {
  const theme = chosen();
  if (theme !== "system") {
    return theme;
  }
  return prefersLight.matches ? "light" : "dark";
}

/** Keeps a choice for a year, or forgets it for "". */
function remember(name, value) {
  const secure = location.protocol === "https:" ? "; Secure" : "";
  document.cookie = name + "=" + value + "; Path=/; Max-Age=" + (value ? 31536000 : 0) + "; SameSite=Lax" + secure;
}

function sync() {
  const theme = chosen();
  document.querySelectorAll("[data-theme-set]").forEach((button) => {
    button.setAttribute("aria-checked", String(button.dataset.themeSet === theme));
  });
  document.querySelectorAll("[data-theme-toggle]").forEach((button) => {
    button.setAttribute("aria-pressed", String(effective() === "light"));
  });
}

/** Applies and remembers a theme, and tells charts to redraw. */
export function set(theme) {
  if (theme === "system") {
    root.removeAttribute("data-theme");
  } else {
    root.setAttribute("data-theme", theme);
  }
  remember("uf_theme", theme === "system" ? "" : theme);
  sync();
  document.dispatchEvent(new CustomEvent("uf:theme", { detail: { theme: effective() } }));
}

document.addEventListener("click", (event) => {
  const choice = event.target.closest("[data-theme-set]");
  if (choice) {
    set(choice.dataset.themeSet);
    return;
  }
  if (event.target.closest("[data-theme-toggle]")) {
    set(effective() === "dark" ? "light" : "dark");
  }
});

document.addEventListener("change", (event) => {
  if (event.target.matches("[data-still-switch]")) {
    root.toggleAttribute("data-still", event.target.checked);
    remember("uf_still", event.target.checked ? "1" : "");
  }
});

prefersLight.addEventListener("change", () => {
  if (chosen() === "system") {
    sync();
    document.dispatchEvent(new CustomEvent("uf:theme", { detail: { theme: effective() } }));
  }
});

sync();
// A form's answer can replace the page, the toggles with it.
document.addEventListener("htmx:afterSettle", (event) => {
  if (event.detail.target === document.body) {
    sync();
  }
});
