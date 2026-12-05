/* The window's state; its panel's script loads when it's first used. */

XPCOMUtils.defineLazyScriptGetter(this, "gWindowPanel", "window-panel.js");

var gWindowState = {
  open() {
    return gWindowPanel.show();
  },
};
