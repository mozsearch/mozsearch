/* A custom element, which window-elements.js loads into each chrome
   document. */

{
  class WindowButton extends WindowElement {
    press() {
      return WindowElement.insertStyles();
    }
  }
  customElements.define("window-button", WindowButton);
}
