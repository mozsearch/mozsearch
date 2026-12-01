// A file every one of the tests' platforms' builds compiles, which isn't
// platform-specific, beside platform-windows.cpp.

namespace platforms {

int platform_probe_shared() { return 2; }

int platform_probe_user() { return platform_probe_shared(); }

}  // namespace platforms
