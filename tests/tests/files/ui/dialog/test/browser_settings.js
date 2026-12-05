/* A test clicking the settings page's button and the dialog's checkbox
   (see tools/languages/semantic_mappings/ui_tests.toml). */

add_task(async function test_clear_cookies() {
  let button = document.getElementById("open-settings");
  EventUtils.synthesizeMouseAtCenter(button, {});
  document.getElementById("clear-cookies").click();
});
