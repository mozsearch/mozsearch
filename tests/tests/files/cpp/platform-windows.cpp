// searchfox-test-platforms: win64 win64-opt
// A file only the tests' Windows builds compile (see build-c.sh), whose
// platforms are Windows's (see the tools' `ConcisePerFileInfo::platforms`),
// for the query language's `platform:` and `platform-only:`.

namespace platforms {

int platform_probe() { return 1; }

}  // namespace platforms
