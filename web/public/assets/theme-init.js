(function () {
  var saved = null;
  try {
    saved = window.localStorage.getItem("tapekeep-console-theme");
  } catch {
    // why: private browsing or blocked storage must never block first paint
  }
  if (saved === "dark" || saved === "light") {
    document.documentElement.setAttribute("data-theme", saved);
  }
})();
