/* The custom elements' base, which the platform loads into each chrome
   document before its own scripts (see tests/js-environments.toml's
   prelude), as Firefox's customElements.js is, and which loads its elements'
   scripts, by a loop. */

(() => {
  class WindowElement {
    static insertStyles() {
      return true;
    }
  }
  window.WindowElement = WindowElement;

  for (let script of ["window-button.js"]) {
    Services.scriptloader.loadSubScript(script, window);
  }
})();
