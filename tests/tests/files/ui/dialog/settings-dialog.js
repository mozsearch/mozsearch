/* The settings dialog's script: its accept button clears the data, and it
   listens for that once it's loaded. */

var TestDataClearer = {
  clearAll() {
    return true;
  },
};

var gSettingsDialog = {
  init() {
    document.addEventListener("dialogaccept", () => {
      this.clear();
    });
  },
  clear() {
    return TestDataClearer.clearAll();
  },
};

window.addEventListener("load", () => gSettingsDialog.init());
