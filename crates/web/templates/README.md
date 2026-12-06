# templates

Askama templates for the dashboard and status pages, checked at compile time
and rendered by the axum server. Development builds reload templates without
recompiling; release builds embed them.

Status pages are plain HTML that Cloudflare can cache and that can be written
to R2 as static fallback copies. Pages use the monitor, incident and plan types
from `uptimeworker-core` directly; there are no separate UI-side types.
