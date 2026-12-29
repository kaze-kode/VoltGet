// SPDX-License-Identifier: AGPL-3.0-only
//! With the `native` feature: compile the C++ shim against libtorrent and link
//! it, its Boost and OpenSSL. Without it there is nothing to build.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "native")]
    native::build();
}

#[cfg(feature = "native")]
mod native {
    use std::path::PathBuf;

    /// The definitions libtorrent's own CMake target exports. A translation
    /// unit compiled without the same ones sees a different ABI.
    const DEFINES: &[&str] = &[
        "BOOST_ASIO_NO_DEPRECATED",
        "BOOST_SYSTEM_USE_UTF8",
        "BOOST_ASIO_ENABLE_CANCELIO",
        "WIN32_LEAN_AND_MEAN",
        "BOOST_ALL_NO_LIB",
        "_SCL_SECURE_NO_DEPRECATE",
        "_CRT_SECURE_NO_DEPRECATE",
        "_SILENCE_CXX17_ALLOCATOR_VOID_DEPRECATION_WARNING",
        "TORRENT_USE_OPENSSL",
        "TORRENT_USE_LIBCRYPTO",
        "TORRENT_SSL_PEERS",
        "OPENSSL_NO_SSL2",
        "OPENSSL_NO_SSL3",
        "OPENSSL_NO_TLS1",
        "OPENSSL_NO_TLS1_1",
        "OPENSSL_NO_DTLS1",
        // As in native/triplets: no source file names compiled in (they name
        // the build machine's folders; check-release-binaries.py).
        "OPENSSL_NO_FILENAMES",
        "BOOST_DISABLE_CURRENT_LOCATION",
    ];

    /// What libtorrent's CMake target exports for a Linux build with the
    /// same options (no deprecated functions, no WebTorrent, OpenSSL): the
    /// `INTERFACE_COMPILE_DEFINITIONS` of its `LibtorrentRasterbarTargets.cmake`.
    const LINUX_DEFINES: &[&str] = &[
        "BOOST_ASIO_NO_DEPRECATED",
        "BOOST_SYSTEM_USE_UTF8",
        "TORRENT_USE_OPENSSL",
        "TORRENT_USE_LIBCRYPTO",
        "TORRENT_SSL_PEERS",
        "OPENSSL_NO_SSL2",
        "OPENSSL_NO_SSL3",
        "OPENSSL_NO_TLS1",
        "OPENSSL_NO_TLS1_1",
        "OPENSSL_NO_DTLS1",
        // As the library itself is built: no source file names compiled in
        // (they name the build machine's folders).
        "BOOST_DISABLE_CURRENT_LOCATION",
    ];

    /// Linux: the shim against a libtorrent built for Linux (a static
    /// `libtorrent-rasterbar.a` with VoltGet's patches) and the
    /// distribution's own OpenSSL 3, linked as `libssl.so.3` and
    /// `libcrypto.so.3` so its security fixes arrive with the system's
    /// updates. The tree is named by `VOLTGET_LIBTORRENT_ROOT`
    /// (`include/{libtorrent,boost,openssl}`, `lib/`).
    ///
    /// Android: the same, except that nothing of it is on the device.
    /// OpenSSL is linked in statically, and so is the NDK's C++ library
    /// (packaging/android/native builds the tree, one per ABI, so the
    /// variable may carry the target: `VOLTGET_LIBTORRENT_ROOT_<target>`).
    fn build_linux(android: bool) {
        let target = std::env::var("TARGET").unwrap_or_default().replace('-', "_");
        let of_target = format!("VOLTGET_LIBTORRENT_ROOT_{target}");
        println!("cargo:rerun-if-env-changed={of_target}");
        if let Ok(r) = std::env::var(&of_target) {
            std::env::set_var("VOLTGET_LIBTORRENT_ROOT", r);
        }
        let root = match std::env::var("VOLTGET_LIBTORRENT_ROOT") {
            Ok(r) => PathBuf::from(r),
            Err(_) => panic!("libtorrent for Linux is not built: set VOLTGET_LIBTORRENT_ROOT to its tree (docs/LINUX.md, Building)"),
        };
        let lib = root.join("lib");
        if !lib.join("libtorrent-rasterbar.a").exists() {
            panic!("{} has no libtorrent-rasterbar.a: VOLTGET_LIBTORRENT_ROOT must name a tree built for Linux", lib.display());
        }
        let mut b = cc::Build::new();
        b.cpp(true).file("shim/lt_shim.cpp").include(root.join("include")).flag_if_supported("-std=c++17").warnings(false);
        // The headers' own file names (asserts) without the build machine's folders.
        b.flag_if_supported(format!("-ffile-prefix-map={}=native", root.display()));
        for d in LINUX_DEFINES {
            b.define(d, None);
        }
        b.define("TORRENT_ABI_VERSION", "100").define("TORRENT_USE_RTC", "0");
        if std::env::var_os("CARGO_FEATURE_TEST_HOOKS").is_some() {
            b.define("VG_TEST_HOOKS", None);
        }
        if android {
            b.cpp_link_stdlib("c++_static");
            println!("cargo:rustc-link-lib=c++abi");
        }
        b.compile("vg_lt_shim");
        println!("cargo:rerun-if-changed={}", lib.join("libtorrent-rasterbar.a").display());
        println!("cargo:rustc-link-search=native={}", lib.display());
        println!("cargo:rustc-link-lib=static=torrent-rasterbar");
        let ssl = if android { "static" } else { "dylib" };
        println!("cargo:rustc-link-lib={ssl}=ssl");
        println!("cargo:rustc-link-lib={ssl}=crypto");
    }

    pub fn build() {
        println!("cargo:rerun-if-env-changed=VOLTGET_LIBTORRENT_ROOT");
        println!("cargo:rerun-if-changed=shim/lt_shim.cpp");
        // The target, not the machine that builds: Linux is cross-built.
        match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
            Ok("linux") => return build_linux(false),
            Ok("android") => return build_linux(true),
            _ => {}
        }
        // The tree named by VOLTGET_LIBTORRENT_ROOT, else the one
        // native/build-native.ps1 builds from the pinned manifest.
        let pinned = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../native/vcpkg_installed/x64-windows-static-rel");
        let root = match std::env::var("VOLTGET_LIBTORRENT_ROOT") {
            Ok(r) => PathBuf::from(r),
            Err(_) if pinned.join("lib").join("torrent-rasterbar.lib").exists() => pinned,
            Err(_) => panic!(
                "libtorrent is not built: run `pwsh native/build-native.ps1 -Vcpkg <vcpkg at the pinned commit>` \
                 (docs/TORRENT.md, Building), or set VOLTGET_LIBTORRENT_ROOT to an installed tree"
            ),
        };
        // libtorrent is built against the static C/C++ runtime; Rust code
        // linked with the DLL one would mix two runtimes in one binary.
        let static_crt = std::env::var("CARGO_CFG_TARGET_FEATURE").is_ok_and(|f| f.split(',').any(|x| x == "crt-static"));
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") && !static_crt {
            panic!(
                "voltget-torrent-lt needs `-C target-feature=+crt-static` (.cargo/config.toml sets it; \
                 RUSTFLAGS or CARGO_ENCODED_RUSTFLAGS replace that file's flags, so add it there too)"
            );
        }
        let mut b = cc::Build::new();
        b.cpp(true)
            .file("shim/lt_shim.cpp")
            .include(root.join("include"))
            .static_crt(true)
            .flag_if_supported("/std:c++17")
            .flag_if_supported("/EHsc")
            .flag_if_supported("/bigobj")
            .warnings(false);
        for d in DEFINES {
            b.define(d, None);
        }
        b.define("TORRENT_ABI_VERSION", "100").define("TORRENT_USE_RTC", "0");
        if std::env::var_os("CARGO_FEATURE_TEST_HOOKS").is_some() {
            b.define("VG_TEST_HOOKS", None);
        }
        b.compile("vg_lt_shim");

        let lib = root.join("lib");
        // A rebuilt native tree must reach every binary: without these, cargo
        // kept binaries it thought fresh, linked against the old libraries.
        for entry in std::fs::read_dir(&lib).expect("VOLTGET_LIBTORRENT_ROOT/lib").flatten() {
            if entry.path().extension().is_some_and(|e| e == "lib") {
                println!("cargo:rerun-if-changed={}", entry.path().display());
            }
        }
        println!("cargo:rustc-link-search=native={}", lib.display());
        println!("cargo:rustc-link-lib=static=torrent-rasterbar");
        println!("cargo:rustc-link-lib=static=libssl");
        println!("cargo:rustc-link-lib=static=libcrypto");
        // Boost's compiled parts carry the toolset and version in their names.
        for entry in std::fs::read_dir(&lib).expect("VOLTGET_LIBTORRENT_ROOT/lib").flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_prefix("boost_").and_then(|_| name.strip_suffix(".lib")) {
                println!("cargo:rustc-link-lib=static={stem}");
            }
        }
        for sys in ["bcrypt", "mswsock", "ws2_32", "iphlpapi", "crypt32", "user32", "advapi32"] {
            println!("cargo:rustc-link-lib={sys}");
        }
    }
}
