# CMake toolchain: Linux x86-64 with glibc 2.35 as the floor, built by Zig's clang on any host.
# VG_ZIG names the zig program; VG_WRAP the folder holding zig-ar and zig-ranlib (build-libtorrent.sh makes both).
set(CMAKE_SYSTEM_NAME Linux)
set(CMAKE_SYSTEM_PROCESSOR x86_64)
set(CMAKE_C_COMPILER "$ENV{VG_ZIG}" cc -target x86_64-linux-gnu.2.35)
set(CMAKE_CXX_COMPILER "$ENV{VG_ZIG}" c++ -target x86_64-linux-gnu.2.35)
set(CMAKE_AR "$ENV{VG_WRAP}/zig-ar$ENV{VG_EXT}")
set(CMAKE_RANLIB "$ENV{VG_WRAP}/zig-ranlib$ENV{VG_EXT}")
set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
set(CMAKE_POSITION_INDEPENDENT_CODE ON)
