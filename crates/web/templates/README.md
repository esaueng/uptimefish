# templates

Askama templates for the dashboard and status pages, compiled into the
binary and type-checked against the view structs in `src/` at build time.
Askama escapes every value for HTML; `|safe` is not used.

- `base.html` is the signed-in frame: navigation, the htmx configuration
  meta tag and the stylesheet. Pages extend it.
- `macros.html` holds form fields with labels, hints and inline errors.
- `*_fields.html`, `*_rows.html` and `channel_test.html` are fragments that
  htmx swaps into a page; they are also included by the full pages.
- `icons.html` holds the hand-drawn SVG icons as macros.
- `public_status.html` is a status page and `subscription.html` the pages
  its email sign-up and links open. They have their own frame, never vary
  by cookie (status pages may be cached), and load only `theme-init.js` and
  `public.js`.

No template has inline scripts, `style` attributes or event-handler
attributes: the Content Security Policy forbids them.
