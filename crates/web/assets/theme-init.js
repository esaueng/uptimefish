// Applies the theme chosen with the toggle (the uf_theme cookie) before the
// page is painted. A classic script loaded without defer, because the
// Content Security Policy allows no inline scripts. Signed-in pages already
// carry it from the server; public status pages, which shared caches keep,
// rely on this. It also marks the page as one where scripts run
// (data-scripts), so that app.css can leave out tools that need them.
(function () {
  "use strict";
  document.documentElement.setAttribute("data-scripts", "");
  try {
    var theme = document.cookie.match(/(?:^|;\s*)uf_theme=(light|dark)(?:;|$)/);
    if (theme) {
      document.documentElement.setAttribute("data-theme", theme[1]);
    }
  } catch (e) {
    // Cookies blocked: follow the system theme.
  }
})();
