# templates

Askama templates for the dashboard and status pages, compiled into the
binary and type-checked against the view structs in `src/` at build time.
Askama escapes every value for HTML; `|safe` is not used.

- `base.html` is the signed-in frame: navigation, the htmx configuration
  meta tag and the stylesheet. Pages extend it and fill `content`; `hero` is
  the band across the window over it, and `frame` replaces both.
- `macros.html` holds form fields with labels, hints and inline errors.
- `dashboard_table.html` is the monitor list, in its page and alone for its
  refresh (`dashboard_poll.html`), and `dashboard_row.html` what one of its
  rows opens to.
- `*_fields.html` and `channel_test.html` are fragments that
  htmx swaps into a page; they are also included by the full pages.
- `lists.html` holds the parts that lists and long sets of boxes share: a
  search field, "Nothing matches" and "Select all".
- `incident_update.html` is the form that posts an update; `incident.html`
  has it above the timeline while an incident is ongoing and below it after.
- `shortcuts.html` is the list that `?` opens, on all signed-in pages.
  `search_*.html` are what quick search shows as you type.
- `art.html` holds the drawings as macros: the trawler, the fish, its bones
  and the sea bed. They are decoration, coloured and moved by app.css.
- `monitor_kind_fields.html` is what the monitor form asks for when another
  kind of check is picked: `monitor_fields.html` for the kind itself, and
  out of band the schedule and advanced fields further down the form.
  `monitor_macros.html` holds the form's own controls.
- `icons.html` holds the hand-drawn SVG icons as macros.
- `theme_mini.html` draws small pictures of the dashboard in a theme's
  colours, `theme_moods.html` the studio's three moods of a brand colour (a
  fragment) and `theme_sample.html` the piece of dashboard beside its form.
- `public_status.html` is a status page and `subscription.html` the pages
  its email sign-up and links open. They have their own frame, never vary
  by cookie (status pages may be cached), and load only `theme-init.js` and
  `public.js`.

No template has inline scripts, `style` attributes or event-handler
attributes: the Content Security Policy forbids them.
