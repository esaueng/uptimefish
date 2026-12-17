// The theme editor's live preview. As its fields change, the page's theme
// stylesheet (link#theme-pack) is pointed at a preview of the draft, so the
// page shows the colours, fonts and corners before they are saved.
//
// The server previews only a draft that passes the contrast checks, and
// answers 422 for one that does not: its colours could hide the messages
// that say what is wrong. Then the page keeps the last preview that passed
// and says so.

let timer = 0;
let latest = "";

async function preview(form) {
  const link = document.getElementById("theme-pack");
  const status = document.getElementById("theme-preview-status");
  if (!link || !form.dataset.preview) {
    return;
  }
  const href = `${form.dataset.preview}?${new URLSearchParams(new FormData(form))}`;
  latest = href;
  let passes = false;
  try {
    const response = await fetch(href, { credentials: "same-origin" });
    passes = response.ok;
  } catch {
    return;
  }
  // A newer edit has started its own check: let it decide.
  if (href !== latest) {
    return;
  }
  if (status) {
    status.hidden = passes;
  }
  if (passes && link.getAttribute("href") !== href) {
    link.setAttribute("href", href);
  }
}

function changed(event) {
  const form = event.target.closest?.("#theme-editor");
  if (!form) {
    return;
  }
  // Colour pickers fire many input events while dragging: wait for a pause.
  clearTimeout(timer);
  timer = setTimeout(() => preview(form), 150);
}

document.addEventListener("input", changed);
document.addEventListener("change", changed);

// A save that comes back with problems replaces the form, but htmx keeps
// the page's head: preview the form as it now stands.
document.addEventListener("htmx:afterSettle", () => {
  const form = document.getElementById("theme-editor");
  if (form) {
    clearTimeout(timer);
    preview(form);
  }
});
