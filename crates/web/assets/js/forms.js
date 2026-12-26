// A form that comes back with errors replaces the page, which leaves focus
// on <body>. Move it to the first field marked invalid, whose error message
// it describes, or to the form's error notice when no single field is to
// blame, so keyboard and screen reader users start where the fix is. One
// that comes back asking to be confirmed starts at the question.

document.addEventListener("htmx:afterSettle", (event) => {
  // Only a submitted form's answer: a background poll must never move focus.
  const status = event.detail.xhr?.status ?? 0;
  if (event.detail.requestConfig?.verb !== "post" || status >= 500) {
    return;
  }
  const target =
    status < 400
      ? document.querySelector("main .confirm > h1[tabindex]")
      : document.querySelector('main [aria-invalid="true"]') || document.querySelector("main .notice.error[tabindex]");
  if (!target) {
    return;
  }
  // htmx scrolls a boosted swap back to the top once it settles, so wait a
  // frame, then focus and bring the field into view.
  requestAnimationFrame(() => {
    target.focus({ preventScroll: true });
    target.scrollIntoView({ block: "center" });
  });
});
