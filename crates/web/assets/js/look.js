// The look toggle: the fish look (the default) or Basic, whose value is
// still "plain", remembered for a year in the uf_look cookie, which the
// server and theme-init.js read back. Basic turns off every decoration and
// animation the fish look adds.
//
// [data-look-set="fish|plain"] buttons choose one;
// [data-look-toggle] switches between them.

const root = document.documentElement;

/** The look in effect: "fish" or "plain". */
export function current() {
  return root.getAttribute("data-look") === "plain" ? "plain" : "fish";
}

function remember(look) {
  const secure = location.protocol === "https:" ? "; Secure" : "";
  document.cookie =
    look === "plain"
      ? "uf_look=plain; Path=/; Max-Age=31536000; SameSite=Lax" + secure
      : "uf_look=; Path=/; Max-Age=0; SameSite=Lax" + secure;
}

function sync() {
  const look = current();
  document.querySelectorAll("[data-look-set]").forEach((button) => {
    button.setAttribute("aria-checked", String(button.dataset.lookSet === look));
  });
  document.querySelectorAll("[data-look-toggle]").forEach((button) => {
    button.setAttribute("aria-pressed", String(look === "plain"));
  });
}

/** Points the favicon at the logo in `look`, keeping its down badge. */
export function favicon(look, down) {
  const link = document.querySelector("link[rel=icon]");
  if (!link) {
    return;
  }
  const name = "favicon" + (look === "plain" ? "-plain" : "") + (down ? "-down" : "") + ".svg";
  link.href = link.href.replace(/favicon[a-z-]*\.svg$/, name);
}

/** Whether the favicon shows the down badge. */
export function faviconDown() {
  const link = document.querySelector("link[rel=icon]");
  return Boolean(link && /-down\.svg$/.test(link.href));
}

/** Applies and remembers a look. */
export function set(look) {
  if (look === "plain") {
    root.setAttribute("data-look", "plain");
  } else {
    root.removeAttribute("data-look");
  }
  remember(look);
  sync();
  favicon(current(), faviconDown());
  document.dispatchEvent(new CustomEvent("uf:look", { detail: { look: current() } }));
}

// The favicon follows the polls: on the dashboard, #monitor-table says
// whether any monitor is down (data-down), whatever the filter shows;
// elsewhere the aquarium's #fish-mood says so once it has loaded.
document.addEventListener("htmx:afterSettle", () => {
  const table = document.getElementById("monitor-table");
  if (table && table.dataset.down) {
    favicon(current(), table.dataset.down === "true");
    return;
  }
  const mood = document.getElementById("fish-mood");
  if (mood && mood.dataset.sea && mood.dataset.sea !== "unknown") {
    favicon(current(), mood.dataset.sea === "down");
  }
});

document.addEventListener("click", (event) => {
  const choice = event.target.closest("[data-look-set]");
  if (choice) {
    set(choice.dataset.lookSet === "plain" ? "plain" : "fish");
    return;
  }
  if (event.target.closest("[data-look-toggle]")) {
    set(current() === "plain" ? "fish" : "plain");
  }
});

sync();
