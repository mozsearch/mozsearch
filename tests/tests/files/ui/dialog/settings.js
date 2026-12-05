/* settings.xhtml's button, which opens the settings dialog by its URL. */

function openSettingsDialog() {
  gSubDialog.open("chrome://global/content/test/dialog/settings-dialog.xhtml");
}

document.getElementById("open-settings").addEventListener("click", () => {
  openSettingsDialog();
});
