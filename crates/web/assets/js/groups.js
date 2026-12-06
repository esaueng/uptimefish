// Collapsible monitor groups on the dashboard. A group header's button
// toggles its rows and aria-expanded; collapsed groups are remembered in
// the uw_collapsed cookie, so the server renders them collapsed on the
// next load and on every refresh, without a flash.

const COOKIE = "uw_collapsed";

function collapsed() {
  const match = document.cookie.match(/(?:^|;\s*)uw_collapsed=([^;]*)/);
  return new Set(match && match[1] ? decodeURIComponent(match[1]).split(".") : []);
}

function save(keys) {
  const value = Array.from(keys).filter((key) => /^[a-z0-9]+$/.test(key)).slice(0, 200).join(".");
  const secure = location.protocol === "https:" ? "; Secure" : "";
  document.cookie = COOKIE + "=" + value + "; Path=/; Max-Age=31536000; SameSite=Lax" + secure;
}

document.addEventListener("click", (event) => {
  const toggle = event.target.closest("[data-group-toggle]");
  if (!toggle) {
    return;
  }
  const body = toggle.closest("tbody");
  const open = toggle.getAttribute("aria-expanded") !== "true";
  toggle.setAttribute("aria-expanded", String(open));
  body.classList.toggle("collapsed", !open);
  const keys = collapsed();
  if (open) {
    keys.delete(toggle.dataset.groupToggle);
  } else {
    keys.add(toggle.dataset.groupToggle);
  }
  save(keys);
});
