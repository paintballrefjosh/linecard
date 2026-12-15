// Runs before the app's bundle: picks the saved theme (same key as src/theme.ts)
// and fills in the real version from the desktop app. A separate file because
// the page's content security policy doesn't allow inline scripts.
(function () {
  try {
    var pref = localStorage.getItem("linecard.theme");
    if (pref === "light" || pref === "dark") document.documentElement.dataset.theme = pref;
  } catch (e) {
    /* storage unavailable: follow the system theme */
  }
  var tauri = window.__TAURI_INTERNALS__;
  if (!tauri || !tauri.invoke) return;
  tauri
    .invoke("plugin:app|version")
    .then(function (v) {
      var show = function () {
        var el = document.getElementById("splash-version");
        if (el) el.textContent = " v" + v;
      };
      if (document.getElementById("splash-version")) show();
      else document.addEventListener("DOMContentLoaded", show);
    })
    .catch(function () {});
})();
