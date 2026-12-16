"use strict";

add_task(async function test_StickyLines() {
  await TestUtils.loadPath("/tests/source/big_cpp.cpp#360");

  const breadcrumbs = frame.contentDocument.querySelector(".breadcrumbs");
  const sticky1 = frame.contentDocument.querySelector("#line-128");
  const sticky2 = frame.contentDocument.querySelector("#line-210");
  const sticky3 = frame.contentDocument.querySelector("#line-348");

  // The "stuck" class is added asynchronously.
  await waitForCondition(() => sticky1.classList.contains("stuck"),
                         "namespace should stuck");
  ok(sticky2.classList.contains("stuck"), "class should stuck");
  ok(sticky3.classList.contains("stuck"), "method should stuck");

  const searchbox = frame.contentDocument.querySelector("#search-box");
  is(searchbox.getBoundingClientRect().bottom,
     breadcrumbs.getBoundingClientRect().top,
     "the breadcrumbs should touch the bottom of the searchbox");
  is(breadcrumbs.getBoundingClientRect().bottom,
     sticky1.getBoundingClientRect().top,
     "the first sticky line should touch the bottom of the breadcrumb");
  is(sticky1.getBoundingClientRect().bottom,
     sticky2.getBoundingClientRect().top,
     "the second sticky line should touch the bottom of the first sticky line");
  is(sticky2.getBoundingClientRect().bottom,
     sticky3.getBoundingClientRect().top,
     "the second sticky line should touch the bottom of the first sticky line");
});

add_task(async function test_StickyLinesVarDecl() {
  await TestUtils.loadPath("/tests/source/cpp/nesting-initializer.cpp");

  const containers = frame.contentDocument.querySelectorAll(".nesting-container");
  is(containers.length, 5);

  is(containers[0].querySelector(".source-line-with-number").id, "line-1",
     "the namespace should have container");
  is(containers[1].querySelector(".source-line-with-number").id, "line-12",
     "long variable decl with a list should have container");
  is(containers[2].querySelector(".source-line-with-number").id, "line-26",
     "callLambda function should have container");
  is(containers[3].querySelector(".source-line-with-number").id, "line-30",
     "foo function should have container");
  is(containers[4].querySelector(".source-line-with-number").id, "line-40",
     "long variable decl with a function call should have container");

  frame.contentDocument.querySelector("#line-44").scrollIntoView();

  await waitForCondition(() => containers[0].firstChild.classList.contains("stuck"),
                         "namespace should stuck");
  ok(containers[3].firstChild.classList.contains("stuck"), "function should stuck");
  ok(containers[4].firstChild.classList.contains("stuck"), "varriable decl should stuck");
});

add_task(async function test_ScrollToStickyLines() {
  await TestUtils.loadPath("/tests/source/big_cpp.cpp#360");

  const breadcrumbs = frame.contentDocument.querySelector(".breadcrumbs");
  const sticky = frame.contentDocument.querySelector("#line-128");

  // The "stuck" class is added asynchronously.
  await waitForCondition(() => sticky.classList.contains("stuck"),
                         "namespace should stuck");

  const lineno = sticky.querySelector(".line-number");

  const scrollTop = frame.contentDocument.documentElement.scrollTop;

  TestUtils.click(lineno);

  await waitForCondition(() => frame.contentDocument.documentElement.scrollTop < scrollTop,
                         "scroll happens");

  await waitForCondition(() => !sticky.classList.contains("stuck"),
                         "namespace should not stuck");
});

// A page loaded again (ex: Ctrl-R) is where it was scrolled to, which the
// browser restores, and has its stuck lines' and breadcrumbs' backgrounds
// before it's scrolled again (see code-highlighter.js's `Sticky`).  Whether
// the browser's restoring scroll fires an event the page's listener hears
// varies (it's before the page's scripts run, as Firefox lays out the page,
// or not), so, after the reload, what's stuck is found again as if it were
// (a new `Sticky`, as the scripts make, at the restored position, without a
// scroll).  (These are last, as the frame's left at the page, whose URL with
// a line's fragment wouldn't load it again.)
async function reloadScrolled(isStuck) {
  const scrollTop = frame.contentDocument.documentElement.scrollTop;
  const loaded = TestUtils.waitForLoad();
  frame.contentWindow.location.reload();
  await loaded;
  const doc = frame.contentDocument;
  await waitForCondition(() => doc.documentElement.scrollTop == scrollTop,
                         "The page loaded again is where it was scrolled to");
  await waitForCondition(() => isStuck(doc), "and what's stuck is");

  for (const elem of doc.querySelectorAll(".stuck")) {
    elem.classList.remove("stuck", "last-stuck");
  }
  frame.contentWindow.Sticky.stuck = [];
  new frame.contentWindow.Sticky.constructor();
  ok(isStuck(doc), "as the page's scripts find, as they run");
  return doc;
}

add_task(async function test_StickyLinesAfterReload() {
  await TestUtils.loadPath("/tests/source/big_cpp.cpp");
  const namespaceStuck = doc => doc.querySelector("#line-128").classList.contains("stuck");
  frame.contentDocument.querySelector("#line-360").scrollIntoView();
  await waitForCondition(() => namespaceStuck(frame.contentDocument),
                         "The namespace's line is stuck once scrolled");

  const doc = await reloadScrolled(namespaceStuck);
  ok(doc.querySelector("#line-210").classList.contains("stuck"), "The class's line is stuck");
  ok(doc.querySelector("#line-348").classList.contains("stuck"), "and the method's");
  ok(doc.querySelector("#line-348").classList.contains("last-stuck"),
     "which is the last stuck line");
  ok(doc.querySelector(".breadcrumbs").classList.contains("stuck"),
     "and the breadcrumbs are stuck");
});

// (A page without source lines, whose breadcrumbs are all that sticks.)
add_task(async function test_StickyBreadcrumbsAfterReload() {
  await TestUtils.loadPath("/searchfox/explore/bug/1975601");
  const breadcrumbsStuck = doc => doc.querySelector(".breadcrumbs").classList.contains("stuck");
  frame.contentDocument.documentElement.scrollTop = 300;
  await waitForCondition(() => breadcrumbsStuck(frame.contentDocument),
                         "The review's breadcrumbs are stuck once scrolled");

  const doc = await reloadScrolled(breadcrumbsStuck);
  ok(doc.querySelector(".breadcrumbs").classList.contains("last-stuck"),
     "The breadcrumbs are the last stuck");
});
