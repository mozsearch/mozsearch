"use strict";

// Hover intent (see blame.js's `BLAME_HOVER_INTENT`): a strip the mouse
// enters while moving across it, as from a review's left column to its right
// one, doesn't show its popup until the mouse settles over it; moving to it,
// or along it, shows it at once.  (Synthetic events are untrusted, and never
// count as crossing, so these give the handler trusted-looking samples.)
add_task(async function test_BlameHoverIntent() {
  await TestUtils.loadPath("/searchfox-line-blame/source/tests/tests/files/blame/blame-phab.txt");

  const win = frame.contentWindow;
  const handler = win.BlameStripHoverHandler;
  const strip = frame.contentDocument.querySelector("#line-1 .blame-strip");
  // (The pointer's positions, as [time, x, y].)
  const moves = points => {
    handler.samples = [];
    for (const [t, x, y] of points) {
      handler.record({ isTrusted: true, timeStamp: t, clientX: x, clientY: y });
    }
  };
  const enter = ([t, x, y]) => ({
    type: "mouseenter",
    isTrusted: true,
    timeStamp: t,
    clientX: x,
    clientY: y,
    target: strip,
  });
  const rightQuickly = [[1000, 100, 50], [1016, 116, 50], [1032, 132, 50]];

  moves(rightQuickly);
  ok(handler.isCrossing(enter([1048, 148, 50])), "Moving right at 1,000 px/s crosses the strip");
  moves([[1000, 100, 50], [1032, 103, 50]]);
  ok(!handler.isCrossing(enter([1048, 105, 50])), "Moving right at 100 px/s moves to it");
  moves([[1000, 100, 50], [1016, 101, 66], [1032, 101, 82]]);
  ok(!handler.isCrossing(enter([1048, 102, 98])), "Moving down along it quickly doesn't cross it");
  moves([[1000, 300, 50], [1016, 292, 50], [1032, 284, 50]]);
  ok(!handler.isCrossing(enter([1048, 276, 50])), "Moving left at 500 px/s doesn't cross it");
  moves([[1000, 300, 50], [1016, 276, 50], [1032, 252, 50]]);
  ok(handler.isCrossing(enter([1048, 228, 50])), "Moving left at 1,500 px/s does");

  // Crossing, its popup waits, and leaving the strip, it doesn't show.
  handler.keepVisible = false;
  win.BlamePopup.triggerElement = null;
  moves(rightQuickly);
  handler.handleEvent(enter([1048, 148, 50]));
  is(handler.pending, strip, "Crossing the strip, its popup waits for the mouse to settle");
  is(win.BlamePopup.triggerElement, null, "and isn't shown");
  handler.handleEvent({ type: "mouseleave", target: strip });
  is(handler.pending, null, "Leaving the strip, its popup doesn't wait anymore");

  // An untrusted mouseenter (as the other webtests dispatch) shows it at once.
  TestUtils.dispatchMouseEvent("mouseenter", strip);
  is(win.BlamePopup.triggerElement, strip, "A synthetic mouseenter shows the popup at once");
});
