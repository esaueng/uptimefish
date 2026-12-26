// Applies the theme and look chosen with the toggles (the uf_theme and
// uf_look cookies) before the page is painted. A classic script loaded
// without defer, because the Content Security Policy allows no inline
// scripts. Signed-in pages already carry both from the server; public
// status pages, which shared caches keep, rely on this for the theme. Their
// look is the page's own setting, rendered as data-look, so a page that
// already has one keeps it. It also marks the page as one where scripts run
// (data-scripts), so that app.css can leave out tools that need them.
(function () {
  "use strict";
  document.documentElement.setAttribute("data-scripts", "");
  try {
    var root = document.documentElement;
    var theme = document.cookie.match(/(?:^|;\s*)uf_theme=(light|dark)(?:;|$)/);
    if (theme) {
      root.setAttribute("data-theme", theme[1]);
    }
    if (!root.hasAttribute("data-look") && /(?:^|;\s*)uf_look=plain(?:;|$)/.test(document.cookie)) {
      root.setAttribute("data-look", "plain");
    }
  } catch (e) {
    // Cookies blocked: follow the system theme and the default look.
  }
})();
