/* The handlers of menu.xhtml's UI elements (see
   tools/languages/semantic_mappings/ui_js.toml): its context menu's command
   listener's `case`, its command set's, and a button's click listener, by
   its lazy getter's element. */

const TestSnapshots = {
  snapshot(reason) {
    return reason;
  },
};

const TestSiteData = {
  clear() {
    return true;
  },
};

document.getElementById("testContextMenu").addEventListener("command", event => {
  switch (event.target.id) {
    case "context-test-snapshot":
      TestSnapshots.snapshot("ContextMenu");
      break;
  }
});

document.getElementById("testCommandSet").addEventListener("command", event => {
  switch (event.target.id) {
    case "Test:Snapshot":
      TestSnapshots.snapshot("Shortcut");
      break;
  }
});

var gTestPanel = {
  get _clearButton() {
    delete this._clearButton;
    return (this._clearButton = document.getElementById("test-clear-button"));
  },

  init() {
    this._clearButton.addEventListener("click", () => this.clearSiteData());
  },

  clearSiteData() {
    TestSiteData.clear();
  },
};
