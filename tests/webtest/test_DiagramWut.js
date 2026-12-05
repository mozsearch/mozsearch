"use strict";

// A wut diagram (`wut:`, a prototype; see wut.js and the tools' cmd_wut.rs)
// of observer/observer.cpp's test-shutdown topic: its sender, Shutdown, in
// the box of the senders whose files every platform builds, collapsed to a
// summary, which its toggle opens; the topic's station in its line's color,
// which the edges to it and from it are drawn in; and its receiver,
// Observer::Observe, in its subsystem's box, collapsed too.
add_task(async function test_DiagramWut() {
  await TestUtils.resetFeatureGate("diagramming");
  await TestUtils.loadQuery("tests", "wut:'test-shutdown'");
  const doc = frame.contentDocument;
  const title = box => box.querySelector(".interactive-graph-cluster-title").textContent;

  ok(doc.querySelector(".wut-legend")?.textContent.includes("test-shutdown"),
     "The legend has the topic");
  const station = doc.querySelector(".interactive-graph-block.wut-event");
  is(station?.querySelector(".interactive-graph-block-text")?.textContent, "test-shutdown",
     "which is a station");
  is(station.style.getPropertyValue("--wut-color"), "var(--wut-line-1)", "in the first line's color");

  const lane = doc.querySelector(".interactive-graph-cluster-lane");
  is(lane && title(lane), "All platforms", "Its sender is in the box of every platform's senders");
  ok(lane.classList.contains("interactive-graph-cluster-collapsed"), "collapsed");
  ok(lane.querySelector(".wut-summary")?.textContent.includes("Shutdown"),
     "to a summary naming it");
  is(lane.querySelectorAll(".wut-dot").length, 1, "with the topic's dot");

  const lines = [...doc.querySelectorAll(".interactive-graph-edge-colored")];
  is(lines.length, 2, "Its edges, from the box to the station and on to the receiver's, are lines");
  ok(lines.every(line => line.style.stroke == "var(--wut-line-1)"), "in the topic's color");

  const receivers = [...doc.querySelectorAll(".interactive-graph-cluster-collapsed")]
    .find(box => box !== lane);
  ok(receivers?.querySelector(".wut-summary")?.textContent.includes("Observer"),
     "The receiver's subsystem's box, collapsed, names its class");

  const block = name => [...doc.querySelectorAll(".interactive-graph-block")]
    .find(node => node.querySelector(".interactive-graph-block-text")?.textContent == name);
  ok(block("Shutdown")?.hidden, "Shutdown's block is hidden in its collapsed box");
  lane.querySelector(".interactive-graph-cluster-toggle").click();
  ok(!block("Shutdown").hidden, "until the box's toggle opens it");
  ok(!doc.querySelector(".interactive-graph-cluster-lane.interactive-graph-cluster-collapsed"),
     "and the box isn't collapsed");
});
