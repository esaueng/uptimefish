// The theme editor's live preview. As its fields change, the page's theme
// stylesheet (link#theme-pack) is pointed at a preview of the draft, so the
// page shows the colours, fonts and corners before they are saved. The
// server compiles the preview from the same checked values it would store.

let timer = 0;

function preview(form) {
  const link = document.getElementById("theme-pack");
  if (!link || !form.dataset.preview) {
    return;
  }
  const query = new URLSearchParams(new FormData(form)).toString();
  const href = `${form.dataset.preview}?${query}`;
  if (link.getAttribute("href") !== href) {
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
  timer = setTimeout(() => preview(form), 120);
}

document.addEventListener("input", changed);
document.addEventListener("change", changed);
