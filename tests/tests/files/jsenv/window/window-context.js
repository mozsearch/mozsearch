/* The window's commands, which window.xhtml's #include loads, and whose
   calls are of window-main.js's global. */

function onWindowCommand() {
  return gWindowState.open();
}

function onWindowLoad() {
  return WindowElement.insertStyles();
}
