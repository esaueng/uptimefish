// Applies the theme chosen with the toggle (the uw_theme cookie) before
// the page is painted. A classic script loaded without defer, because the
// Content Security Policy allows no inline scripts. Signed-in pages already
// carry the theme from the server; public status pages, which shared caches
// keep, rely on this.
(function () {
  "use strict";
  try {
    var match = document.cookie.match(/(?:^|;\s*)uw_theme=(light|dark)(?:;|$)/);
    if (match) {
      document.documentElement.setAttribute("data-theme", match[1]);
    }
  } catch (e) {
    // Cookies blocked: follow the system theme.
  }
})();
