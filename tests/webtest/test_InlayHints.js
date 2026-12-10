"use strict";

// Listings' inlay hints (see inlay-hints.js): the panel's "Hints" lens shows
// the types the code doesn't spell out (ex: locks.cpp's `auto counters`), at
// its mode's level, as text which isn't the line's, and remembers its mode.
add_task(async function test_InlayHints() {
  const path = "/tests/source/locks/locks.cpp";
  await TestUtils.loadPath(path);
  let doc = frame.contentDocument;
  const settings = () =>
    JSON.parse(frame.contentWindow.localStorage.getItem(frame.contentWindow.storageKey("settings")));

  ok(doc.querySelector("#file").dataset.inlayHints, "The listing has inlay hints");
  let lens = doc.querySelector(".panel .lens-hints");
  ok(lens, "Its panel has a Hints lens");
  const pressed = () => lens.querySelector('.lens-modes button[aria-pressed="true"]')?.dataset.mode;
  const mode = m => TestUtils.click(lens.querySelector(`.lens-modes button[data-mode="${m}"]`));
  is(pressed(), "off", "Off by default");
  ok(!doc.querySelector(".inlay-hint"), "and the hints aren't loaded");

  const line = doc.querySelector("#line-173 code");
  const text = line.textContent;
  mode("some");
  await TestUtils.waitForCondition(() => line.querySelector(".inlay-hint-type"), "Some loads the hints");
  const hint = line.querySelector(".inlay-hint-type");
  ok(hint.previousSibling.textContent.endsWith("counters"), "The auto variable's hint is after its name");
  ok(hint.dataset.t.includes("AutoLock"), `with its type (${hint.dataset.t})`);
  isnot(frame.contentWindow.getComputedStyle(hint).display, "none", "shown");
  is(line.textContent, text, "without changing the line's text");
  is(settings().settings.inlayHints.mode, "some", "The lens changes the setting");

  mode("off");
  is(frame.contentWindow.getComputedStyle(hint).display, "none", "Off hides them");

  mode("all");
  await TestUtils.loadPath(path);
  doc = frame.contentDocument;
  lens = doc.querySelector(".panel .lens-hints");
  is(pressed(), "all", "The mode is remembered");
  await TestUtils.waitForCondition(() => doc.querySelector("#line-173 .inlay-hint-type"),
                                   "and its hints load with the page");
  mode("off");
});
