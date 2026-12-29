set(VCPKG_TARGET_ARCHITECTURE x64)
set(VCPKG_CRT_LINKAGE static)
set(VCPKG_LIBRARY_LINKAGE static)
set(VCPKG_BUILD_TYPE release)

# No source file names compiled in: OpenSSL's error and assert records and
# Boost's source locations (Boost.Asio's error codes) otherwise carry the full
# path of each file, which names the build machine's folders (and on a
# developer's machine its user name). scripts/check-release-binaries.py fails
# a release that has any. The shim (voltget-torrent-lt/build.rs) defines the
# same, so every translation unit sees the same headers.
set(VCPKG_C_FLAGS "/DOPENSSL_NO_FILENAMES /DBOOST_DISABLE_CURRENT_LOCATION")
set(VCPKG_CXX_FLAGS "/DOPENSSL_NO_FILENAMES /DBOOST_DISABLE_CURRENT_LOCATION")
