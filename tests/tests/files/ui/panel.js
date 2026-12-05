/* panel.xhtml's handlers (see tools/languages/semantic_mappings/ui_js.toml):
   the icon's click opens the panel (by its lazy getter's element), whose
   button's command forgets the site. */

const TestForgetter = {
  forget(site) {
    return site;
  },
};

var gTestSiteHandler = {
  get _panel() {
    delete this._panel;
    return (this._panel = document.getElementById("test-site-panel"));
  },

  handleIconEvent(event) {
    this._openPanel(event);
  },

  _openPanel(event) {
    PanelMultiView.openPopup(this._panel, event.target, {});
  },

  init() {
    document.getElementById("test-site-panel-forget").addEventListener("command", () => this.forget());
  },

  forget() {
    TestForgetter.forget("example.com");
  },
};

document.getElementById("test-panel-window").addEventListener("click", event => {
  switch (event.target.id) {
    case "test-icon-box":
      gTestSiteHandler.handleIconEvent(event);
      break;
  }
});
