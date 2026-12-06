# templates

Askama templates for the dashboard and status pages, compiled into the
binary and type-checked against the view structs in `src/` at build time.
Askama escapes every value for HTML; `|safe` is not used.

- `base.html` is the signed-in frame: navigation, the htmx configuration
  meta tag and the stylesheet. Pages extend it.
- `macros.html` holds form fields with labels, hints and inline errors.
- `*_fields.html`, `*_rows.html` and `channel_test.html` are fragments that
  htmx swaps into a page; they are also included by the full pages.
- `public_status.html` is a status page. It has its own frame and loads no
  scripts.

No template has inline scripts, `style` attributes or event-handler
attributes: the Content Security Policy forbids them.
