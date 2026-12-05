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

// A wut diagram's node's context menu goes to its uses of the events; and
// the diagram's facets start with its events, its subject.
add_task(async function test_DiagramWut_uses_facets() {
  await TestUtils.resetFeatureGate("diagramming");
  await TestUtils.loadQuery("tests", "wut:'test-shutdown'");
  const doc = frame.contentDocument;
  const facets = [...doc.querySelectorAll(".facet[data-facet]")].map(facet => facet.dataset.facet);
  is(facets[0], "event", "The first facet is the events'");
  doc.querySelector(".interactive-graph-cluster-lane .interactive-graph-cluster-toggle").click();
  const block = [...doc.querySelectorAll(".interactive-graph-block")]
    .find(node => node.querySelector(".interactive-graph-block-text")?.textContent == "Shutdown");
  TestUtils.click(block);
  const menu = doc.querySelector("#context-menu");
  await TestUtils.waitForShown(menu, "Shutdown's context menu is shown");
  const use = [...menu.querySelectorAll("a")].find(a => a.textContent.startsWith("Go to use of"));
  is(use?.textContent, "Go to use of NotifyObservers (observer.cpp:40)", "with its use of the topic");
  ok(use.getAttribute("href").endsWith("/source/observer/observer.cpp#40"), "which goes to its line");
});

// Blob URLs, split by owners (`wut-split:owner`): blob/thumbnail.sys.mjs's
// Thumbnail makes one and revokes it, so its box has both; its module's
// leakedURL makes one which nothing revokes, so its box is dashed.  An
// expanded box links to its code's trace, which a click shows in a lightbox,
// which Escape closes, back to the diagram.
add_task(async function test_DiagramWut_blob_split() {
  await TestUtils.resetFeatureGate("diagramming");
  await TestUtils.loadQuery("tests", "wut-sym:BLOBURL_blob wut-split:owner");
  const doc = frame.contentDocument;
  const title = box => box.querySelector(".interactive-graph-cluster-title").textContent;
  const flows = [...doc.querySelectorAll(".interactive-graph-cluster-flow")];
  is(flows.map(title).sort().join(" | "),
     "Thumbnail — 1 creates, 1 revokes | thumbnail.sys.mjs — 1 creates, nothing revokes",
     "Each owner's blob URLs are a diagram of their own");
  const thumbnail = flows.find(box => title(box).startsWith("Thumbnail"));
  const leaked = flows.find(box => title(box).startsWith("thumbnail.sys.mjs"));
  ok(leaked.classList.contains("wut-flow-unpaired") && !thumbnail.classList.contains("wut-flow-unpaired"),
     "and the one which revokes none is dashed");
  const link = thumbnail.querySelector(".wut-trace-link");
  ok(link?.getAttribute("href").includes(encodeURIComponent("follow-forward:")),
     "Thumbnail's box links to the trace of where its blob URL goes");
  link.click();
  const lightbox = doc.querySelector(".wut-lightbox");
  ok(lightbox, "which a click shows in a lightbox");
  is(lightbox.querySelector("iframe").getAttribute("src"), link.getAttribute("href"), "of the link's page");
  doc.dispatchEvent(new frame.contentWindow.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  ok(!doc.querySelector(".wut-lightbox"), "which Escape closes");
  ok(doc.querySelector(".interactive-graph-cluster-flow"), "back to the diagram");
});
