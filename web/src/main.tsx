import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App, SIGNED_OUT_KEY } from "./App";
import "./console.css";

const rootEl = document.getElementById("root");
if (rootEl) {
  // why: after signing out, Back can bring this page from the browser's memory, with private titles on it
  window.addEventListener("pagehide", () => {
    rootEl.style.display = "none";
  });
  window.addEventListener("pageshow", (event) => {
    if (event.persisted) window.location.reload();
  });
  // why: signing out in one tab signs out all of them, but the others still show what they had
  window.addEventListener("storage", (event) => {
    if (event.key === SIGNED_OUT_KEY) window.location.reload();
  });
  createRoot(rootEl).render(
    <StrictMode>
      <App />
    </StrictMode>,
  );
}
