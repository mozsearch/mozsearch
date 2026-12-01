"use strict";

// A query preset (see the tools' query/presets.toml) adds its terms to the
// query: its page names it, and its query box keeps it, with the query as it
// was asked.

add_task(async function test_QueryPreset() {
  await TestUtils.loadPath("/tests/query/mobile?q=platform_probe");
  const doc = frame.contentDocument;
  const banner = doc.querySelector(".query-preset");
  ok(banner, "The page names its preset");
  ok(banner.textContent.includes("platform:mobile"),
     `The preset's terms are on its page: ${banner?.textContent}`);
  is(doc.querySelector("#search-box").getAttribute("action"), "/tests/query/mobile",
     "Its query box keeps the preset");
  is(doc.querySelector("#query").value, "platform_probe",
     "Its query box has the query without the preset's terms");
  // (The tests' platforms are desktop ones: their Windows-only file is left
  // out, but not their files which aren't platform-specific.)
  ok(!doc.querySelector('a[href*="/source/cpp/platform-windows.cpp"]'),
     "Its results leave out files only other platforms build");
  ok(doc.querySelector('a[href*="/source/cpp/platform-shared.cpp"]'),
     "Its results keep files which aren't platform-specific");
  ok(banner.querySelector('a[href^="/tests/query/default?q="]'),
     "The page links to the query without the preset");

  // (Android's alone.)
  await TestUtils.loadPath("/tests/query/android?q=platform_probe");
  ok(frame.contentDocument.querySelector(".query-preset")?.textContent.includes("platform:android"),
     "The android preset's terms are Android's alone");

  const unknown = await fetch("/tests/query/nope?q=platform_probe", { cache: "no-store" });
  is(unknown.status, 404, "A preset there isn't is a 404");
});
