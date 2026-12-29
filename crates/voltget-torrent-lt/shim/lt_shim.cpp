// SPDX-License-Identifier: AGPL-3.0-only
// A narrow C ABI over libtorrent sessions, for voltget-torrent-lt.
//
// Rules this file keeps:
// * No exception and no C++ lifetime crosses the boundary. Every entry point
//   catches everything; torrents are named by a 64-bit id the shim hands out,
//   never by a libtorrent handle.
// * Failures are typed (vg_lt_err.code) with a message for the log.
// * Nothing here blocks a caller on libtorrent's network thread unless the
//   function says so ("blocking"): status, file progress and per-adapter
//   numbers are served from caches that the shim's own pump thread refreshes.
//   Rust calls the blocking functions off its async runtime.
// * Variable-length results are handed out in buffers the shim allocates
//   (vg_lt_free releases them), so no caller can race a size.
//
// The pump thread is the only consumer of alerts. It keeps, per torrent, the
// latest status, the last error, whether a flush finished, the latest resume
// data, the per-adapter accounting of verified bytes, and a bounded queue of
// typed events for Rust to drain.

#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/alert_types.hpp>
#include <libtorrent/announce_entry.hpp>
#include <libtorrent/aux_/enum_net.hpp>
#include <libtorrent/create_torrent.hpp>
#include <libtorrent/ip_filter.hpp>
#include <libtorrent/load_torrent.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/mmap_disk_io.hpp>
#include <libtorrent/posix_disk_io.hpp>
#include <libtorrent/pread_disk_io.hpp>
#include <libtorrent/peer_info.hpp>
#include <libtorrent/read_resume_data.hpp>
#include <libtorrent/session.hpp>
#include <libtorrent/session_params.hpp>
#include <libtorrent/extensions.hpp>
#include <libtorrent/extensions/smart_ban.hpp>
#include <libtorrent/extensions/ut_metadata.hpp>
#include <libtorrent/extensions/ut_pex.hpp>
#include <set>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/torrent_handle.hpp>
#include <libtorrent/torrent_info.hpp>
#include <libtorrent/torrent_status.hpp>
#include <libtorrent/version.hpp>
#include <libtorrent/write_resume_data.hpp>

#include <algorithm>
#include <atomic>
#if defined(VG_TEST_HOOKS) && defined(_WIN32)
#include <windows.h>  // the test hook reads the process environment
#endif
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <exception>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_map>
#include <vector>

namespace lt = libtorrent;
using clk = std::chrono::steady_clock;

extern "C" {

enum vg_lt_code {
    VG_OK = 0,
    VG_NO_SUCH_TORRENT = 1,
    VG_NO_METADATA = 2,
    VG_INVALID = 3,
    VG_IO = 4,
    VG_TIMEOUT = 5,
    VG_NATIVE = 6,
    VG_UNKNOWN_SETTING = 7,
    VG_NOT_FOUND = 8,
    VG_NAMES_DIFFER = 9,
};

struct vg_lt_err {
    int code;
    char message[256];
};

// One session setting, by libtorrent's own name (settings_pack).
struct vg_lt_setting {
    const char* name;
    int kind;  // 0 int, 1 bool, 2 string
    long long ival;
    const char* sval;
};

enum vg_add_flags : unsigned long long {
    VG_ADD_PAUSED = 1ull << 0,
    VG_ADD_UPLOAD_MODE = 1ull << 1,
    VG_ADD_SEQUENTIAL = 1ull << 2,
    VG_ADD_SUPER_SEEDING = 1ull << 3,
    VG_ADD_SHARE_MODE = 1ull << 4,
    VG_ADD_NO_DHT = 1ull << 5,
    VG_ADD_NO_PEX = 1ull << 6,
    VG_ADD_NO_LSD = 1ull << 7,
    VG_ADD_FLATTEN_ROOT = 1ull << 8,
    VG_ADD_ACCOUNT_BLOCKS = 1ull << 9,  // attribute verified bytes per local address
    VG_ADD_ONLY_GIVEN_TRACKERS = 1ull << 10,  // the trackers given replace the torrent's own
};

struct vg_lt_add_params {
    const uint8_t* torrent;  // .torrent bytes, or
    size_t torrent_len;
    const char* magnet;      // a magnet link, or
    const uint8_t* resume;   // resume data (it carries the torrent)
    size_t resume_len;
    const char* save_path;   // UTF-8
    const uint8_t* file_prios;  // per file 0..7; none: all at 4
    size_t nprios;
    unsigned long long flags;
    const char* const* peers;  // "ip:port"
    size_t npeers;
    const char* const* trackers;
    const int* tracker_tiers;
    size_t ntrackers;
    const char* const* url_seeds;
    size_t nseeds;
    int download_limit;  // bytes/s, <= 0 none
    int upload_limit;
    int max_connections;  // <= 0 unlimited
    int max_uploads;
    long long uploaded_before;  // the all-time upload total, when no resume data carries it
    const int* renamed_index;   // files the user renamed: index, and
    const char* const* renamed_path;  // path relative to save_path, '/'-separated
    size_t nrenamed;
    // Where the caller expects each file, by index: '/'-separated below
    // save_path, "" for padding. Given (nexpect > 0): any difference refuses
    // the torrent before the session sees it (VG_NAMES_DIFFER).
    const char* const* expect_names;
    size_t nexpect;
};

// Torrent flags that can change while it runs.
enum vg_tflags : unsigned {
    VG_TF_SEQUENTIAL = 1u << 0,
    VG_TF_SUPER_SEEDING = 1u << 1,
    VG_TF_SHARE_MODE = 1u << 2,
    VG_TF_UPLOAD_MODE = 1u << 3,
    // Read only (status): the torrent may not use the DHT, peer exchange or
    // local discovery (a private torrent is added so).
    VG_TF_NO_DHT = 1u << 4,
    VG_TF_NO_PEX = 1u << 5,
    VG_TF_NO_LSD = 1u << 6,
};

struct vg_lt_status {
    int state;  // lt::torrent_status::state_t
    int paused;
    int finished;
    int seeding;
    int has_metadata;
    int flushed;  // a flush asked for with VG_OP_FLUSH has finished
    int moving_storage;
    int tflags;  // vg_tflags
    long long total_wanted;
    long long total_wanted_done;
    long long total_done;
    long long total;
    long long all_time_download;
    long long all_time_upload;
    long long total_failed_bytes;
    long long total_redundant_bytes;
    long long net_verified;  // bytes of pieces downloaded and verified in this session
    long long net_failed;    // bytes of pieces downloaded and failing their hash
    int download_payload_rate;
    int upload_payload_rate;
    int num_peers;
    int num_seeds;
    int num_complete;
    int num_incomplete;
    int list_seeds;
    int list_peers;
    int connect_candidates;
    int progress_ppm;
    float distributed_copies;
    long long next_announce_ms;
    long long seeding_secs;
    long long active_secs;
    long long resume_gen;  // increases each time fresh resume data arrives
    long long session_upload;    // payload sent since the torrent was added
    long long session_download;  // payload received since the torrent was added
    int error_code;
    char error[256];
};

struct vg_lt_peer {
    char remote[64];
    char local[64];
    char client[64];
    long long total_download;
    long long total_upload;
    int payload_down_rate;
    int payload_up_rate;
    unsigned flags;  // bit0 seed, 1 utp, 2 rc4, 3 plaintext-encrypted, 4 on parole, 5 snubbed, 6 interesting, 7 choked us, 8 outgoing, 9 web seed
    unsigned source;  // lt::peer_source_flags_t bits
    int progress_ppm;
    int hashfails;
};

struct vg_lt_tracker {
    // The whole address, or nothing: an address cut short could show part of
    // a secret in it as if it were a name (TOR-D7). `url_cut` says one was
    // too long to hand over, and `url` is then empty.
    char url[4096];
    int url_cut;
    int tier;
    int fails;
    int verified;
    int updating;
    int start_sent;
    int complete_sent;
    long long next_announce_s;  // -1 unknown
    long long min_announce_s;
    int scrape_complete;  // -1 unknown
    int scrape_incomplete;
    int scrape_downloaded;
    int source;
    char message[256];     // a warning from an endpoint that announced fine
    char last_error[256];  // why an endpoint is failing
    // libtorrent announces once per listen endpoint (IPv4, IPv6, each
    // adapter). One that cannot reach the tracker (IPv6 to an IPv4 address)
    // fails while another works: a tracker works when any endpoint does.
    int ok_endpoints;       // announced, and nothing failed since
    int failing_endpoints;  // failing now
};

struct vg_lt_adapter {
    char local_ip[48];
    long long verified;
    long long failed;
    long long redundant;
    int connections;
    int download_rate;
};

struct vg_lt_file {
    char* path;  // UTF-8, '/' separated; freed with the array by vg_lt_free_files
    long long size;
    int pad;
};

struct vg_lt_event {
    int kind;
    long long id;
    long long a;
    long long b;
    char text[256];
};

enum vg_event_kind {
    VG_EV_METADATA = 1,
    VG_EV_FINISHED = 2,
    VG_EV_FLUSHED = 3,
    VG_EV_ERROR = 4,
    VG_EV_STORAGE_MOVED = 5,
    VG_EV_STORAGE_MOVE_FAILED = 6,
    VG_EV_FILE_RENAMED = 7,
    VG_EV_FILE_RENAME_FAILED = 8,
    VG_EV_RESUME_SAVED = 9,
    VG_EV_RESUME_FAILED = 10,
    VG_EV_HASH_FAILED = 11,
    VG_EV_PEER_BANNED = 12,
    VG_EV_ALERTS_DROPPED = 13,
    VG_EV_TRACKER_ERROR = 14,
    VG_EV_TRACKER_REPLY = 15,
    VG_EV_PORTMAP = 16,
    VG_EV_PORTMAP_ERROR = 17,
    VG_EV_CHECKED = 18,
    VG_EV_LISTEN_FAILED = 19,
    VG_EV_WEB_SEED_ERROR = 20,
    VG_EV_FILE_PRIO = 21,
    VG_EV_SCRAPE_REPLY = 22,
    VG_EV_SCRAPE_FAILED = 23,
    VG_EV_PEER_BLOCKED = 24,
    VG_EV_EVENTS_DROPPED = 25,
};

struct vg_lt_ip_range {
    uint8_t first[16];
    uint8_t last[16];
    int v6;
    int blocked;
};

struct vg_lt_create_params {
    const char* root;  // the file or folder to share
    int piece_size;    // 0: automatic
    int v1_only;
    int v2_only;
    int private_flag;
    const char* const* trackers;
    const int* tracker_tiers;
    size_t ntrackers;
    const char* const* url_seeds;
    size_t nseeds;
    const char* comment;
    const char* creator;
    long long* progress_pieces;  // pieces hashed so far (written, read by the caller)
    long long* total_pieces;
    const int* cancel;  // non-zero: stop
};

}  // extern "C"

namespace {

void set_err(vg_lt_err* err, int code, std::string const& msg) {
    if (!err) return;
    err->code = code;
    std::size_t n = msg.size() < sizeof(err->message) - 1 ? msg.size() : sizeof(err->message) - 1;
    std::memcpy(err->message, msg.data(), n);
    err->message[n] = 0;
}

void put(char* out, std::size_t cap, std::string const& s) {
    if (!out || cap == 0) return;
    std::size_t n = s.size() < cap - 1 ? s.size() : cap - 1;
    std::memcpy(out, s.data(), n);
    out[n] = 0;
}

std::string endpoint_str(lt::tcp::endpoint const& ep) {
    std::string a = ep.address().to_string();
    if (ep.address().is_v6()) a = "[" + a + "]";
    return a + ":" + std::to_string(ep.port());
}

bool parse_endpoint(std::string const& s, lt::tcp::endpoint& out) {
    auto colon = s.rfind(':');
    if (colon == std::string::npos) return false;
    std::string host = s.substr(0, colon);
    if (!host.empty() && host.front() == '[' && host.back() == ']') host = host.substr(1, host.size() - 2);
    lt::error_code ec;
    auto addr = lt::make_address(host, ec);
    if (ec) return false;
    int port = std::atoi(s.c_str() + colon + 1);
    if (port <= 0 || port > 65535) return false;
    out = lt::tcp::endpoint(addr, std::uint16_t(port));
    return true;
}

template <class T>
T* alloc_array(std::size_t n) {
    if (n == 0) n = 1;
    return static_cast<T*>(std::calloc(n, sizeof(T)));
}

uint8_t* alloc_bytes(std::vector<char> const& v, size_t* len) {
    auto* p = static_cast<uint8_t*>(std::malloc(v.empty() ? 1 : v.size()));
    if (p && !v.empty()) std::memcpy(p, v.data(), v.size());
    if (len) *len = v.size();
    return p;
}

char* alloc_cstr(std::string const& s) {
    auto* p = static_cast<char*>(std::malloc(s.size() + 1));
    if (p) std::memcpy(p, s.c_str(), s.size() + 1);
    return p;
}

// What one torrent's verified bytes came over: by local address.
struct AdapterBytes {
    long long verified = 0;
    long long failed = 0;
    long long redundant = 0;
    int connections = 0;
    int download_rate = 0;
};

struct Torrent {
    lt::torrent_handle handle;
    std::shared_ptr<const lt::torrent_info> ti;
    bool account_blocks = false;
    std::string error;
    int error_code = 0;
    bool flush_waiting = false;
    bool flushed = false;
    std::vector<char> torrent_file;  // set once the metadata is known
    std::vector<char> resume;        // latest resume data
    long long resume_gen = 0;
    lt::torrent_status status;
    std::vector<std::int64_t> file_progress;
    long long net_verified = 0;
    long long net_failed = 0;
    // Checking its files (after add or a recheck): pieces verified now came
    // from the disk, never from the network. Cleared by torrent_checked_alert,
    // which libtorrent posts after every piece the check verified.
    bool checking = true;
    // Who each block of a piece not yet judged came over, by remote
    // endpoint: the connection it was asked of (block_downloading), replaced
    // by the one it arrived from (block_finished) when that is known first.
    // Charged at the piece's verdict: verified on piece_finished, failed on
    // hash_failed. The verdict does not wait for the arrival alerts:
    // libtorrent posts those only when a block's write lands, which can be
    // after the verdict, and never once the torrent is complete (its piece
    // picker is gone) -- a fast web seed's last blocks would go uncounted.
    std::unordered_map<int, std::map<int, std::string>> who;
    std::map<std::string, AdapterBytes> adapters;
    // Remote endpoint -> local address, as learned (a lookup or a peer list);
    // kept after the connection closes, for its blocks' later verdicts.
    std::map<std::string, std::string> local_of;
    // Settled bytes (verified, failed) from a connection the last peer list
    // did not have yet (a web seed can bring a whole file within the second
    // between two lists): charged to its adapter once a list names it.
    std::map<std::string, std::pair<long long, long long>> unresolved;
    // A connection not in the last peer list sent a block: list them now.
    bool need_refresh = false;
    // A piece was verified (or failed) since per-file progress was last read.
    bool progress_dirty = false;

    struct Read {
        bool done = false;
        std::string error;
        std::vector<char> data;
    };
    std::map<int, Read> reads;
};

constexpr std::size_t MAX_EVENTS = 8192;

struct Session {
    std::unique_ptr<lt::session> ses;
    std::mutex mu;
    std::condition_variable read_done;
    std::mutex one_read;
    std::map<std::int64_t, Torrent> torrents;
    std::unordered_map<lt::torrent_handle, std::int64_t> by_handle_map;
    std::int64_t next_id = 1;
    std::atomic<bool> stop{false};
    std::thread pump;
    std::deque<vg_lt_event> events;
    long long events_dropped = 0;

    Torrent* find(std::int64_t id) {
        auto it = torrents.find(id);
        return it == torrents.end() ? nullptr : &it->second;
    }

    std::int64_t id_of(lt::torrent_handle const& h) {
        auto it = by_handle_map.find(h);
        return it == by_handle_map.end() ? 0 : it->second;
    }

    Torrent* by_handle(lt::torrent_handle const& h) {
        auto id = id_of(h);
        return id ? find(id) : nullptr;
    }

    void event(int kind, std::int64_t id, long long a = 0, long long b = 0, std::string const& text = {}) {
        if (events.size() >= MAX_EVENTS) {
            events.pop_front();
            ++events_dropped;
        }
        vg_lt_event e{};
        e.kind = kind;
        e.id = id;
        e.a = a;
        e.b = b;
        put(e.text, sizeof(e.text), text);
        events.push_back(e);
    }

    static long long block_bytes(Torrent const& t, int piece, int block) {
        if (!t.ti) return 16 * 1024;
        long long const ps = t.ti->piece_size(lt::piece_index_t(piece));
        long long const off = static_cast<long long>(block) * 16 * 1024;
        long long const rest = ps - off;
        return rest < 16 * 1024 ? (rest > 0 ? rest : 0) : 16 * 1024;
    }

    // The torrent's own bytes in a piece: its length less any padding (BEP 47).
    // A v2 or hybrid torrent pads every file to a whole piece; those zeros are
    // never fetched and are nobody's data, so they are never counted as
    // downloaded.
    static long long real_bytes(Torrent const& t, lt::piece_index_t piece) {
        if (!t.ti) return 0;
        auto const& fs = t.ti->layout();
        long long const ps = t.ti->piece_size(piece);
        long long n = 0;
        for (auto const& s : fs.map_block(piece, 0, static_cast<int>(ps))) {
            if (!fs.pad_file_at(s.file_index)) n += s.size;
        }
        return n;
    }

    // Charge `bytes` from `remote` to its adapter: verified or failed. A
    // connection the peer list does not know yet is held by its remote
    // endpoint until it does.
    static void charge(Torrent& t, std::string const& remote, long long bytes, bool verified) {
        auto l = t.local_of.find(remote);
        if (l != t.local_of.end()) {
            (verified ? t.adapters[l->second].verified : t.adapters[l->second].failed) += bytes;
        } else {
            (verified ? t.unresolved[remote].first : t.unresolved[remote].second) += bytes;
            if (remote != "?") t.need_refresh = true;
        }
    }

    // A piece's verdict: each of its blocks is charged, verified or failed,
    // to the adapter of the connection it came over.
    static void settle(Torrent& t, lt::piece_index_t index, bool verified) {
        int const piece = static_cast<int>(index);
        auto it = t.who.find(piece);
        if (it == t.who.end()) return;
        for (auto const& [block, remote] : it->second) charge(t, remote, block_bytes(t, piece, block), verified);
        t.who.erase(it);
    }

    // A connection just seen at work (a block asked of it, or received from
    // it) whose local address is not known yet: ask libtorrent now, while it is
    // surely still open (a web seed on a fast line can bring a whole file and
    // close before the next one-second list). Asked again on its next alert
    // until known: a connection still being made has no local address yet.
    static void learn_local(Torrent& t, std::string const& remote) {
        learn_local_with(t, remote, [&t](std::vector<PeerSeen>& out) {
            std::vector<lt::peer_info> peers;
            try {
                t.handle.get_peer_info(peers);
            } catch (...) {
                return false;
            }
            out = seen_of(peers);
            return true;
        });
    }

    // What a peer list says of one connection: its remote endpoint, its local
    // address (unspecified while the connection is still being made), its rate.
    struct PeerSeen {
        std::string remote;
        lt::address local;
        int down_rate = 0;
    };

    static std::vector<PeerSeen> seen_of(std::vector<lt::peer_info> const& peers) {
        std::vector<PeerSeen> out;
        out.reserve(peers.size());
        for (auto const& p : peers) out.push_back({endpoint_str(p.remote_endpoint()), p.local_endpoint().address(), p.payload_down_speed});
        return out;
    }

    // Each connection's adapter, from a peer list: a connection still being
    // made has no local address yet, so it is no adapter and nothing is kept
    // for it; what was learned is kept after the connection closes (its
    // blocks' verdicts may come later). Bytes held for a connection now known
    // go to its adapter, once.
    static void learn_from(Torrent& t, std::vector<PeerSeen> const& peers) {
        for (auto const& p : peers) {
            if (p.local.is_unspecified()) continue;
            t.local_of[p.remote] = p.local.to_string();
        }
        for (auto it = t.unresolved.begin(); it != t.unresolved.end();) {
            auto l = t.local_of.find(it->first);
            if (l == t.local_of.end()) {
                ++it;
                continue;
            }
            t.adapters[l->second].verified += it->second.first;
            t.adapters[l->second].failed += it->second.second;
            it = t.unresolved.erase(it);
        }
    }

    // A connection just seen at work whose adapter is not known yet: list the
    // connections now (`fetch`), and again on its next alert while it is still
    // unknown (the first list may show it still being made).
    template <class Fetch>
    static void learn_local_with(Torrent& t, std::string const& remote, Fetch&& fetch) {
        if (remote == "?" || t.local_of.count(remote)) return;
        std::vector<PeerSeen> peers;
        if (!fetch(peers)) return;
        learn_from(t, peers);
    }

    // The one-second peer list: each adapter's connections and rate now, and
    // what the list teaches of the connections' adapters.
    static void apply_peer_list(Torrent& t, std::vector<PeerSeen> const& peers) {
        for (auto& [ip, ab] : t.adapters) {
            ab.connections = 0;
            ab.download_rate = 0;
        }
        for (auto const& p : peers) {
            if (p.local.is_unspecified()) continue;
            auto& ab = t.adapters[p.local.to_string()];
            ab.connections += 1;
            ab.download_rate += p.down_rate;
        }
        learn_from(t, peers);
        forget_closed(t, peers);
    }

    // What is learned of closed connections is kept for their blocks' later
    // verdicts, but not without bound: peers that keep coming back from new
    // endpoints would grow it for as long as the torrent is in the session
    // (audit run 3). Past the bound, only connections the list still names
    // and those a block still waits on are kept.
    static constexpr std::size_t kMaxLearned = 4096;
    static void forget_closed(Torrent& t, std::vector<PeerSeen> const& peers) {
        if (t.local_of.size() <= kMaxLearned) return;
        std::set<std::string> keep;
        for (auto const& p : peers) keep.insert(p.remote);
        for (auto const& [piece, blocks] : t.who) {
            for (auto const& [block, remote] : blocks) keep.insert(remote);
        }
        for (auto it = t.local_of.begin(); it != t.local_of.end();) {
            it = keep.count(it->first) ? std::next(it) : t.local_of.erase(it);
        }
    }

    // Under mu.
    void handle_alert(lt::alert* a) {
        if (auto* su = lt::alert_cast<lt::state_update_alert>(a)) {
            for (auto const& st : su->status) {
                if (Torrent* t = by_handle(st.handle)) t->status = st;
            }
        } else if (auto* bf = lt::alert_cast<lt::block_finished_alert>(a)) {
            Torrent* t = by_handle(bf->handle);
            if (!t || !t->account_blocks) return;
            std::string remote = "?";
            if (auto const* ep = std::get_if<lt::aux::noexcept_movable<lt::tcp::endpoint>>(&bf->ep)) remote = endpoint_str(*ep);
            learn_local(*t, remote);
            if (remote != "?" && !t->local_of.count(remote)) t->need_refresh = true;
            // Arrived before its piece was judged: the exact connection. One
            // arriving after it was already charged to the one it was asked of.
            auto w = t->who.find(static_cast<int>(bf->piece_index));
            if (w != t->who.end()) w->second[bf->block_index] = remote;
        } else if (auto* bd = lt::alert_cast<lt::block_downloading_alert>(a)) {
            Torrent* t = by_handle(bd->handle);
            if (!t || !t->account_blocks) return;
            std::string remote = "?";
            if (auto const* ep = std::get_if<lt::aux::noexcept_movable<lt::tcp::endpoint>>(&bd->ep)) remote = endpoint_str(*ep);
            learn_local(*t, remote);
            t->who[static_cast<int>(bd->piece_index)][bd->block_index] = remote;
        } else if (auto* pf = lt::alert_cast<lt::piece_finished_alert>(a)) {
            if (Torrent* t = by_handle(pf->handle)) {
                t->progress_dirty = true;
                if (t->checking) return;
                t->net_verified += real_bytes(*t, pf->piece_index);
                if (t->account_blocks) settle(*t, pf->piece_index, true);
            }
        } else if (auto* hf = lt::alert_cast<lt::hash_failed_alert>(a)) {
            if (Torrent* t = by_handle(hf->handle)) {
                int const piece = static_cast<int>(hf->piece_index);
                t->net_failed += real_bytes(*t, hf->piece_index);
                if (t->account_blocks) settle(*t, hf->piece_index, false);
                event(VG_EV_HASH_FAILED, id_of(hf->handle), piece);
            }
        } else if (auto* m = lt::alert_cast<lt::metadata_received_alert>(a)) {
            if (Torrent* t = by_handle(m->handle)) {
                t->handle.save_resume_data(lt::torrent_handle::save_info_dict);
                event(VG_EV_METADATA, id_of(m->handle));
            }
        } else if (auto* r = lt::alert_cast<lt::save_resume_data_alert>(a)) {
            if (Torrent* t = by_handle(r->handle)) {
                t->resume = lt::write_resume_data_buf(r->params);
                ++t->resume_gen;
                if (r->params.ti) {
                    t->ti = r->params.ti;
                    if (t->torrent_file.empty()) {
                        try {
                            auto atp = r->params;
                            atp.renamed_files.clear();
                            t->torrent_file = lt::write_torrent_file_buf(atp, lt::write_flags::allow_missing_piece_layer);
                        } catch (...) {
                            // A v2 (or hybrid) info dictionary fetched from peers has
                            // no piece layers yet, and writing it whole can throw.
                            // The info dictionary alone, already checked against the
                            // torrent's identity, is all VoltGet's reader needs.
                            auto sec = r->params.ti->info_section();
                            static char const head[] = "d4:info";
                            t->torrent_file.assign(head, head + sizeof(head) - 1);
                            t->torrent_file.insert(t->torrent_file.end(), sec.begin(), sec.end());
                            t->torrent_file.push_back('e');
                        }
                    }
                }
                event(VG_EV_RESUME_SAVED, id_of(r->handle), t->resume_gen);
            }
        } else if (auto* rf = lt::alert_cast<lt::save_resume_data_failed_alert>(a)) {
            if (by_handle(rf->handle)) event(VG_EV_RESUME_FAILED, id_of(rf->handle), rf->error.value(), 0, rf->error.message());
        } else if (auto* c = lt::alert_cast<lt::cache_flushed_alert>(a)) {
            if (Torrent* t = by_handle(c->handle)) {
                if (t->flush_waiting) {
                    t->flush_waiting = false;
                    t->flushed = true;
                    event(VG_EV_FLUSHED, id_of(c->handle));
                }
            }
        } else if (auto* rp = lt::alert_cast<lt::read_piece_alert>(a)) {
            if (Torrent* t = by_handle(rp->handle)) {
                auto it = t->reads.find(static_cast<int>(rp->piece));
                if (it != t->reads.end() && !it->second.done) {
                    it->second.done = true;
                    if (rp->error) it->second.error = rp->error.message();
                    else it->second.data.assign(rp->buffer.get(), rp->buffer.get() + rp->size);
                    read_done.notify_all();
                }
            }
        } else if (auto* fin = lt::alert_cast<lt::torrent_finished_alert>(a)) {
            if (by_handle(fin->handle)) event(VG_EV_FINISHED, id_of(fin->handle));
        } else if (auto* ck = lt::alert_cast<lt::torrent_checked_alert>(a)) {
            if (Torrent* t = by_handle(ck->handle)) {
                t->checking = false;
                event(VG_EV_CHECKED, id_of(ck->handle));
            }
        } else if (auto* e = lt::alert_cast<lt::torrent_error_alert>(a)) {
            if (Torrent* t = by_handle(e->handle)) {
                t->error = e->error.message();
                t->error_code = e->error.value();
                event(VG_EV_ERROR, id_of(e->handle), e->error.value(), 0, t->error);
            }
        } else if (auto* fe = lt::alert_cast<lt::file_error_alert>(a)) {
            if (Torrent* t = by_handle(fe->handle)) {
                t->error = fe->error.message();
                t->error_code = fe->error.value();
                event(VG_EV_ERROR, id_of(fe->handle), fe->error.value(), 1, t->error);
            }
        } else if (auto* tr = lt::alert_cast<lt::torrent_resumed_alert>(a)) {
            // A resumed torrent's old error no longer describes it.
            if (Torrent* t = by_handle(tr->handle)) {
                t->error.clear();
                t->error_code = 0;
            }
        } else if (auto* sm = lt::alert_cast<lt::storage_moved_alert>(a)) {
            if (by_handle(sm->handle)) event(VG_EV_STORAGE_MOVED, id_of(sm->handle), 0, 0, sm->storage_path());
        } else if (auto* smf = lt::alert_cast<lt::storage_moved_failed_alert>(a)) {
            if (by_handle(smf->handle)) event(VG_EV_STORAGE_MOVE_FAILED, id_of(smf->handle), smf->error.value(), 0, smf->error.message());
        } else if (auto* fr = lt::alert_cast<lt::file_renamed_alert>(a)) {
            if (by_handle(fr->handle)) event(VG_EV_FILE_RENAMED, id_of(fr->handle), static_cast<int>(fr->index), 0, fr->new_name());
        } else if (auto* frf = lt::alert_cast<lt::file_rename_failed_alert>(a)) {
            if (by_handle(frf->handle)) event(VG_EV_FILE_RENAME_FAILED, id_of(frf->handle), static_cast<int>(frf->index), frf->error.value(), frf->error.message());
        } else if (auto* pb = lt::alert_cast<lt::peer_ban_alert>(a)) {
            std::string who;
            if (auto const* ep = std::get_if<lt::aux::noexcept_movable<lt::tcp::endpoint>>(&pb->ep)) who = endpoint_str(*ep);
            if (by_handle(pb->handle)) event(VG_EV_PEER_BANNED, id_of(pb->handle), 0, 0, who);
        } else if (auto* blk = lt::alert_cast<lt::peer_blocked_alert>(a)) {
            if (by_handle(blk->handle)) event(VG_EV_PEER_BLOCKED, id_of(blk->handle), blk->reason);
        } else if (auto* te = lt::alert_cast<lt::tracker_error_alert>(a)) {
            if (by_handle(te->handle)) event(VG_EV_TRACKER_ERROR, id_of(te->handle), te->times_in_row, te->error.value(), te->tracker_url());
        } else if (auto* trp = lt::alert_cast<lt::tracker_reply_alert>(a)) {
            if (by_handle(trp->handle)) event(VG_EV_TRACKER_REPLY, id_of(trp->handle), trp->num_peers, 0, trp->tracker_url());
        } else if (auto* sr = lt::alert_cast<lt::scrape_reply_alert>(a)) {
            if (by_handle(sr->handle)) event(VG_EV_SCRAPE_REPLY, id_of(sr->handle), sr->complete, sr->incomplete, sr->tracker_url());
        } else if (auto* sf = lt::alert_cast<lt::scrape_failed_alert>(a)) {
            if (by_handle(sf->handle)) event(VG_EV_SCRAPE_FAILED, id_of(sf->handle), sf->error.value(), 0, sf->tracker_url());
        } else if (auto* us = lt::alert_cast<lt::url_seed_alert>(a)) {
            if (by_handle(us->handle)) event(VG_EV_WEB_SEED_ERROR, id_of(us->handle), us->error.value(), 0, us->server_url());
        } else if (auto* fp = lt::alert_cast<lt::file_prio_alert>(a)) {
            if (by_handle(fp->handle)) event(VG_EV_FILE_PRIO, id_of(fp->handle), fp->error.value());
        } else if (auto* pm = lt::alert_cast<lt::portmap_alert>(a)) {
            event(VG_EV_PORTMAP, 0, static_cast<int>(pm->map_transport), pm->external_port);
        } else if (auto* pe = lt::alert_cast<lt::portmap_error_alert>(a)) {
            event(VG_EV_PORTMAP_ERROR, 0, static_cast<int>(pe->map_transport), 0, pe->error.message());
        } else if (auto* lf = lt::alert_cast<lt::listen_failed_alert>(a)) {
            event(VG_EV_LISTEN_FAILED, 0, lf->port, 0, lf->error.message());
        } else if (auto* ad = lt::alert_cast<lt::alerts_dropped_alert>(a)) {
            event(VG_EV_ALERTS_DROPPED, 0, static_cast<long long>(ad->dropped_alerts.count()));
        }
    }

    // Verified bytes per file, four times a second, for torrents that can
    // still change (downloading or checking): progress is the chosen files'
    // own bytes, exactly, not whole pieces.
    void refresh_progress() {
        std::vector<std::pair<std::int64_t, lt::torrent_handle>> hs;
        {
            std::lock_guard<std::mutex> g(mu);
            for (auto& [id, t] : torrents) {
                // Paused or seeding, nothing changes -- except a piece whose
                // hash check finished after the pause (progress_dirty).
                bool const settled = !t.file_progress.empty() && !t.progress_dirty
                    && ((t.status.flags & lt::torrent_flags::paused) || t.status.is_seeding);
                if (t.status.has_metadata && !settled) {
                    t.progress_dirty = false;
                    hs.emplace_back(id, t.handle);
                }
            }
        }
        for (auto& [id, h] : hs) {
            if (stop.load()) return;
            std::vector<std::int64_t> fp;
            try {
                h.file_progress(fp, lt::torrent_handle::piece_granularity);
            } catch (...) {
                continue;
            }
            std::lock_guard<std::mutex> g(mu);
            if (Torrent* t = find(id)) t->file_progress = std::move(fp);
        }
    }

    // Peer lists and per-adapter rates, once a second (or at once for the
    // torrents a new connection sent blocks to: `only_new`), off the callers'
    // threads. Handles are copied under the lock, asked outside it.
    void refresh(bool only_new = false) {
        std::vector<std::pair<std::int64_t, lt::torrent_handle>> hs;
        {
            std::lock_guard<std::mutex> g(mu);
            for (auto& [id, t] : torrents) {
                if (only_new && !t.need_refresh) continue;
                t.need_refresh = false;
                hs.emplace_back(id, t.handle);
            }
        }
        for (auto& [id, h] : hs) {
            if (stop.load()) return;
            std::vector<lt::peer_info> peers;
            try {
                h.get_peer_info(peers);
            } catch (...) {
                continue;
            }
            auto seen = seen_of(peers);
            std::lock_guard<std::mutex> g(mu);
            Torrent* t = find(id);
            if (!t) continue;
            apply_peer_list(*t, seen);
        }
    }

    void run_pump() {
        auto last_post = clk::now() - std::chrono::seconds(1);
        auto last_refresh = clk::now();
        while (!stop.load()) {
            std::vector<lt::alert*> alerts;
            // Taking alerts can fail only for want of memory. The pump carries
            // on, as it does for an alert it cannot handle, rather than end
            // the whole process from its thread (TOR-D7).
            try {
                ses->wait_for_alert(std::chrono::milliseconds(50));
                ses->pop_alerts(&alerts);
            } catch (...) {
                std::this_thread::sleep_for(std::chrono::milliseconds(50));
                continue;
            }
            bool new_connections = false;
            {
                std::lock_guard<std::mutex> g(mu);
                for (auto* a : alerts) {
                    try {
                        handle_alert(a);
                    } catch (...) {
                    }
                }
                if (events_dropped) {
                    long long n = events_dropped;
                    events_dropped = 0;
                    event(VG_EV_EVENTS_DROPPED, 0, n);
                }
                for (auto const& [id, t] : torrents) new_connections = new_connections || t.need_refresh;
            }
            // A connection sent blocks before any list named it: list now,
            // while it is still open, so its bytes find their adapter.
            if (new_connections) refresh(true);
            auto now = clk::now();
            if (now - last_post >= std::chrono::milliseconds(250)) {
                try {
                    ses->post_torrent_updates();
                } catch (...) {
                }
                refresh_progress();
                last_post = now;
            }
            if (now - last_refresh >= std::chrono::seconds(1)) {
                refresh();
                last_refresh = clk::now();
            }
        }
    }
};

// VoltGet's own session options travel with the settings, named `vg_*`; they
// are read when the session is made and are not libtorrent settings.
bool is_vg_option(vg_lt_setting const& s) { return s.name && std::strncmp(s.name, "vg_", 3) == 0; }

// A torrent plugin, given to the session at construction.
struct TorrentPlugin : lt::plugin {
    using Factory = std::shared_ptr<lt::torrent_plugin> (*)(lt::torrent_handle const&, lt::client_data_t);
    explicit TorrentPlugin(Factory f) : make(f) {}
    std::shared_ptr<lt::torrent_plugin> new_torrent(lt::torrent_handle const& h, lt::client_data_t u) override { return make(h, u); }
    Factory make;
};

// The session's plugins, named rather than left to a default (they are
// libtorrent's defaults): metadata from peers (magnet links), peer exchange
// (it never runs for a private torrent), and smart ban (meant to single out
// the sender of a bad block once its piece passes; libtorrent creates none
// for v2 or hybrid torrents, whose per-block hashes name the bad block).
// Bad peers are dealt with by libtorrent's core in any case: a piece that
// fails puts its senders on parole (use_parole_mode), and a piece that fails
// with one sender bans that sender.
std::vector<std::shared_ptr<lt::plugin>> vg_plugins() {
    return {
        std::make_shared<TorrentPlugin>(&lt::create_ut_metadata_plugin),
        std::make_shared<TorrentPlugin>(&lt::create_ut_pex_plugin),
        std::make_shared<TorrentPlugin>(&lt::create_smart_ban_plugin),
    };
}

// libtorrent's filter from VoltGet's ranges (later rules win where they overlap).
lt::ip_filter build_filter(vg_lt_ip_range const* r, std::size_t n) {
    lt::ip_filter f;
    for (std::size_t i = 0; i < n; ++i) {
        lt::address a, b;
        if (r[i].v6) {
            lt::address_v6::bytes_type x, y;
            std::memcpy(x.data(), r[i].first, 16);
            std::memcpy(y.data(), r[i].last, 16);
            a = lt::address_v6(x);
            b = lt::address_v6(y);
        } else {
            lt::address_v4::bytes_type x, y;
            std::memcpy(x.data(), r[i].first, 4);
            std::memcpy(y.data(), r[i].last, 4);
            a = lt::address_v4(x);
            b = lt::address_v4(y);
        }
        f.add_rule(a, b, r[i].blocked ? lt::ip_filter::blocked : 0);
    }
    return f;
}

int apply_one(lt::settings_pack& p, vg_lt_setting const& s, vg_lt_err* err) {
    if (!s.name) return VG_INVALID;
    if (is_vg_option(s)) return VG_OK;
    int const id = lt::setting_by_name(s.name);
    if (id < 0) {
        set_err(err, VG_UNKNOWN_SETTING, std::string("unknown setting: ") + s.name);
        return VG_UNKNOWN_SETTING;
    }
    switch (id & lt::settings_pack::type_mask) {
        case lt::settings_pack::string_type_base:
            p.set_str(id, s.sval ? s.sval : "");
            break;
        case lt::settings_pack::int_type_base:
            p.set_int(id, static_cast<int>(s.ival));
            break;
        case lt::settings_pack::bool_type_base:
            p.set_bool(id, s.ival != 0);
            break;
        default:
            set_err(err, VG_INVALID, std::string("setting of unknown type: ") + s.name);
            return VG_INVALID;
    }
    return VG_OK;
}

}  // namespace

#define VG_GUARD_BEGIN try {
#define VG_GUARD_END(err, ret)                           \
    }                                                    \
    catch (std::exception const& e) {                    \
        set_err(err, VG_NATIVE, e.what());               \
        return ret;                                      \
    }                                                    \
    catch (...) {                                        \
        set_err(err, VG_NATIVE, "unknown native error"); \
        return ret;                                      \
    }

extern "C" {

const char* vg_lt_version() { return lt::version(); }

void vg_lt_free(void* p) { std::free(p); }

// libtorrent 2.1.2 loads Windows' adapter-list API (iphlpapi.dll) on first use
// and marks it loaded before LoadLibraryA has returned (aux::get_library_handle).
// A session whose network thread lists the adapters while another session's
// thread is loading it is told GetAdaptersAddresses does not exist and falls
// back to an IPv4-only list without adapter names: no IPv6 listen socket at all,
// and every socket "local network" (no DHT, no announce to internet trackers).
// Loaded here once, on one thread, before any session exists (S15).
static std::atomic<bool> network_apis_loaded{false};
static void load_network_apis() {
    static std::once_flag once;
    std::call_once(once, [] {
        lt::io_context ios;
        lt::error_code ec;
        auto const ifs = lt::aux::enum_net_interfaces(ios, ec);
        lt::aux::enum_routes(ios, ec);
        // Only GetAdaptersAddresses names the adapters; the fallback does not.
        network_apis_loaded = std::any_of(ifs.begin(), ifs.end(), [](lt::aux::ip_interface const& i) { return i.name[0] != 0; });
    });
}
#ifdef VG_TEST_HOOKS
static std::atomic<int> sessions_started{0};
static std::atomic<int> sessions_started_early{0};
#endif

// `ranges`: the IP filter, in force from the session's first moment (no
// window in which a filtered peer, tracker or DHT node could be reached).
void* vg_lt_session_new(vg_lt_setting const* items, std::size_t n, uint8_t const* state, std::size_t state_len, vg_lt_ip_range const* ranges, std::size_t nranges, vg_lt_err* err) {
    VG_GUARD_BEGIN
    load_network_apis();
    lt::session_params params;
    if (state && state_len) {
        try {
            params = lt::read_session_params({reinterpret_cast<char const*>(state), std::ptrdiff_t(state_len)}, lt::session_handle::save_dht_state);
        } catch (...) {
            // Unreadable state is only a cold DHT start.
            params = lt::session_params();
        }
    }
    // Only VoltGet's own settings: nothing restored overrides them.
    lt::settings_pack p;
    for (std::size_t i = 0; i < n; ++i) {
        int rc = apply_one(p, items[i], err);
        if (rc != VG_OK) return nullptr;
    }
    params.settings = p;
    params.ip_filter = build_filter(ranges, nranges);
    params.extensions = vg_plugins();
    // How files are read and written (vg_disk_io): memory-mapped (libtorrent's
    // default on Windows), pread/pwrite with libtorrent's own cache, or plain
    // POSIX-style calls.
    for (std::size_t i = 0; i < n; ++i) {
        if (!is_vg_option(items[i]) || std::strcmp(items[i].name, "vg_disk_io") != 0) continue;
        std::string const v = items[i].sval ? items[i].sval : "";
        if (v == "mmap") params.disk_io_constructor = lt::mmap_disk_io_constructor;
        else if (v == "pread") params.disk_io_constructor = lt::pread_disk_io_constructor;
        else if (v == "posix") params.disk_io_constructor = lt::posix_disk_io_constructor;
        else if (!v.empty()) {
            set_err(err, VG_INVALID, "unknown vg_disk_io: " + v);
            return nullptr;
        }
    }
    auto s = std::make_unique<Session>();
#ifdef VG_TEST_HOOKS
    ++sessions_started;
    if (!network_apis_loaded) ++sessions_started_early;
#endif
    s->ses = std::make_unique<lt::session>(std::move(params));
    // Every peer is in the global class, whose rate limits are the user's:
    // libtorrent would otherwise exempt peers on the local network (its
    // "local" class), and a LAN peer would ignore VoltGet's one download limit.
    {
        lt::ip_filter classes;
        std::uint32_t const global = 1u << static_cast<std::uint32_t>(lt::session::global_peer_class_id);
        classes.add_rule(lt::make_address("0.0.0.0"), lt::make_address("255.255.255.255"), global);
        classes.add_rule(lt::make_address("::"), lt::make_address("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"), global);
        s->ses->set_peer_class_filter(classes);
    }
    Session* raw = s.get();
    s->pump = std::thread([raw] { raw->run_pump(); });
    return s.release();
    VG_GUARD_END(err, nullptr)
}

// Stops the pump, then aborts the session and waits for it to close (trackers
// get their `stopped`, bounded by stop_tracker_timeout; files are closed).
// Rust saves every torrent's resume data before calling this.
void vg_lt_session_free(void* p) {
    auto* s = static_cast<Session*>(p);
    if (!s) return;
    try {
        s->stop.store(true);
        if (s->pump.joinable()) s->pump.join();
        lt::session_proxy proxy = s->ses->abort();
        s->ses.reset();
    } catch (...) {
    }
    delete s;
}

int vg_lt_apply_settings(void* p, vg_lt_setting const* items, std::size_t n, vg_lt_err* err) {
    VG_GUARD_BEGIN
    lt::settings_pack sp;
    for (std::size_t i = 0; i < n; ++i) {
        int rc = apply_one(sp, items[i], err);
        if (rc != VG_OK) return rc;
    }
    static_cast<Session*>(p)->ses->apply_settings(std::move(sp));
    return VG_OK;
    VG_GUARD_END(err, VG_NATIVE)
}

// The session's DHT state, to start from next time (blocking). Allocated.
uint8_t* vg_lt_session_state(void* p, std::size_t* len, vg_lt_err* err) {
    VG_GUARD_BEGIN
    auto sp = static_cast<Session*>(p)->ses->session_state(lt::session_handle::save_dht_state);
    return alloc_bytes(lt::write_session_params_buf(sp, lt::session_handle::save_dht_state), len);
    VG_GUARD_END(err, nullptr)
}

int vg_lt_listen_port(void* p) {
    try {
        return static_cast<Session*>(p)->ses->listen_port();
    } catch (...) {
        return 0;
    }
}

// Changes the interfaces. With `reconnect`, every running torrent drops its
// connections and makes new ones under the new list: libtorrent keeps
// existing connections when the list changes.
int vg_lt_set_interfaces(void* p, const char* listen, const char* outgoing, int reconnect) {
    auto* s = static_cast<Session*>(p);
    try {
        lt::settings_pack sp;
        sp.set_str(lt::settings_pack::listen_interfaces, listen ? listen : "");
        sp.set_str(lt::settings_pack::outgoing_interfaces, outgoing ? outgoing : "");
        s->ses->apply_settings(sp);
        if (reconnect) {
            std::vector<lt::torrent_handle> running;
            {
                std::lock_guard<std::mutex> g(s->mu);
                for (auto& [_, t] : s->torrents) {
                    if (!(t.status.flags & lt::torrent_flags::paused)) running.push_back(t.handle);
                }
            }
            for (auto& h : running) {
                h.pause();
                h.resume();
            }
        }
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

int vg_lt_set_ip_filter(void* p, vg_lt_ip_range const* r, std::size_t n, vg_lt_err* err) {
    VG_GUARD_BEGIN
    static_cast<Session*>(p)->ses->set_ip_filter(build_filter(r, n));
    return VG_OK;
    VG_GUARD_END(err, VG_NATIVE)
}

// Audit run 3, F27. Where libtorrent will write each file of `atp` -- its own
// reading of the names (sanitize_append_path_element), its renaming of
// duplicates (load_torrent_buffer's renamed_files), the flattening, resume
// data and the user's renames, applied as torrent::init applies them
// (renamed_files::import_filenames) -- against where the caller expects it,
// padding against padding. The first file that differs, or -1. A torrent
// with no metadata cannot be checked: it differs.
static int first_unexpected_file(lt::add_torrent_params const& atp, vg_lt_add_params const* a) {
    if (!atp.ti) return 0;
    auto const& fs = atp.ti->layout();
    if (fs.num_files() <= 0 || std::size_t(fs.num_files()) != a->nexpect) return 0;
    lt::renamed_files rf;
    rf.import_filenames(fs, atp.renamed_files);
    for (int i = 0; i < fs.num_files(); ++i) {
        lt::file_index_t const f(i);
        char const* want = a->expect_names[i] ? a->expect_names[i] : "";
        if (fs.pad_file_at(f)) {
            // Never written; it must be padding to the caller too.
            if (*want) return i;
            continue;
        }
        if (!*want || rf.file_absolute_path(fs, f)) return i;
        std::string got = rf.file_path(fs, f, "");
        for (auto& c : got)
            if (c == '\\') c = '/';
        if (got != want) return i;
    }
    return -1;
}

// Adds a torrent from .torrent bytes, a magnet link, or resume data (which
// carries its own info dict). Returns its id, or -1 with `err` set.
// Blocking (it waits for libtorrent to accept the torrent).
std::int64_t vg_lt_add(void* p, vg_lt_add_params const* a, vg_lt_err* err) {
    auto* s = static_cast<Session*>(p);
    VG_GUARD_BEGIN
    lt::add_torrent_params atp;
    lt::load_torrent_limits limits;
    limits.max_buffer_size = 32 * 1024 * 1024;
    limits.max_pieces = 0x200000;
    limits.max_decode_depth = 64;
    limits.max_decode_tokens = 4000000;
    if (a->resume && a->resume_len) {
        lt::error_code ec;
        atp = lt::read_resume_data({reinterpret_cast<char const*>(a->resume), std::ptrdiff_t(a->resume_len)}, ec, limits);
        if (ec) {
            set_err(err, VG_INVALID, "resume data: " + ec.message());
            return -1;
        }
    } else if (a->torrent && a->torrent_len) {
        atp = lt::load_torrent_buffer({reinterpret_cast<char const*>(a->torrent), std::ptrdiff_t(a->torrent_len)}, limits);
    } else if (a->magnet && *a->magnet) {
        lt::error_code ec;
        atp = lt::parse_magnet_uri(a->magnet, ec);
        if (ec) {
            set_err(err, VG_INVALID, "magnet: " + ec.message());
            return -1;
        }
    } else {
        set_err(err, VG_INVALID, "nothing to add");
        return -1;
    }
    atp.save_path = a->save_path ? a->save_path : "";
    if (a->nprios) {
        // Resume data also holds the earlier choice as a priority for each
        // piece, which libtorrent would put over the files' given here: a file
        // chosen since would never be fetched.
        atp.piece_priorities.clear();
        atp.file_priorities.clear();
        for (std::size_t i = 0; i < a->nprios; ++i) atp.file_priorities.push_back(lt::download_priority_t(a->file_prios[i] > 7 ? 7 : a->file_prios[i]));
    }
    // VoltGet's queue decides what runs, never libtorrent's.
    atp.flags &= ~lt::torrent_flags::auto_managed;
    atp.flags |= lt::torrent_flags::update_subscribe;
    auto set = [&](unsigned long long bit, lt::torrent_flags_t f) {
        if (a->flags & bit) atp.flags |= f; else atp.flags &= ~f;
    };
    set(VG_ADD_PAUSED, lt::torrent_flags::paused);
    set(VG_ADD_UPLOAD_MODE, lt::torrent_flags::upload_mode);
    set(VG_ADD_SEQUENTIAL, lt::torrent_flags::sequential_download);
    set(VG_ADD_SUPER_SEEDING, lt::torrent_flags::super_seeding);
    set(VG_ADD_SHARE_MODE, lt::torrent_flags::share_mode);
    if (a->flags & VG_ADD_NO_DHT) atp.flags |= lt::torrent_flags::disable_dht;
    if (a->flags & VG_ADD_NO_PEX) atp.flags |= lt::torrent_flags::disable_pex;
    if (a->flags & VG_ADD_NO_LSD) atp.flags |= lt::torrent_flags::disable_lsd;
    if (a->flags & VG_ADD_ONLY_GIVEN_TRACKERS) {
        atp.trackers.clear();
        atp.tracker_tiers.clear();
    }
    if (!(a->resume && a->resume_len) && a->uploaded_before > 0) atp.total_uploaded = a->uploaded_before;
    for (std::size_t i = 0; i < a->ntrackers; ++i) {
        if (!a->trackers[i] || !*a->trackers[i]) continue;
        std::string url = a->trackers[i];
        bool known = false;
        for (auto const& t : atp.trackers) known = known || t == url;
        if (known) continue;
        atp.tracker_tiers.resize(atp.trackers.size(), 0);
        atp.trackers.push_back(url);
        atp.tracker_tiers.push_back(a->tracker_tiers ? a->tracker_tiers[i] : 0);
    }
    for (std::size_t i = 0; i < a->nseeds; ++i) {
        if (!a->url_seeds[i] || !*a->url_seeds[i]) continue;
        std::string url = a->url_seeds[i];
        bool known = false;
        for (auto const& u : atp.url_seeds) known = known || u == url;
        if (!known) atp.url_seeds.push_back(url);
    }
    // libtorrent puts a multi-file torrent's files under a folder named after
    // the torrent; the caller chose the exact folder, so each file is renamed
    // without that first component (unless resume data already maps it).
    if ((a->flags & VG_ADD_FLATTEN_ROOT) && atp.ti && atp.ti->num_files() > 0 && atp.renamed_files.empty()) {
        auto const& fs = atp.ti->layout();
        std::string const root = fs.name();
        for (int i = 0; i < fs.num_files(); ++i) {
            lt::file_index_t const f(i);
            std::string const path = fs.file_path(f);
            if (path.size() > root.size() + 1 && path.compare(0, root.size(), root) == 0
                && (path[root.size()] == '\\' || path[root.size()] == '/'))
                atp.renamed_files[f] = path.substr(root.size() + 1);
        }
    }
    // The user's renames, over everything above: the Core keeps them and gives
    // them on every add, so resume data that is not believed loses none.
    for (std::size_t i = 0; i < a->nrenamed; ++i) {
        if (!a->renamed_path[i] || !*a->renamed_path[i]) continue;
        std::string path = a->renamed_path[i];
#ifdef _WIN32
        // Windows' own separator; elsewhere a backslash is part of a name.
        for (auto& c : path)
            if (c == '/') c = '\\';
#endif
        atp.renamed_files[lt::file_index_t(a->renamed_index[i])] = path;
    }
    if (a->nexpect) {
        int const differs = first_unexpected_file(atp, a);
        if (differs >= 0) {
            set_err(err, VG_NAMES_DIFFER, "libtorrent would write file " + std::to_string(differs)
                + " of this torrent under another name than VoltGet checked; it was not added");
            return -1;
        }
    }
    atp.download_limit = a->download_limit > 0 ? a->download_limit : -1;
    atp.upload_limit = a->upload_limit > 0 ? a->upload_limit : -1;
    atp.max_connections = a->max_connections > 0 ? a->max_connections : -1;
    atp.max_uploads = a->max_uploads > 0 ? a->max_uploads : -1;
    for (std::size_t i = 0; i < a->npeers; ++i) {
        lt::tcp::endpoint ep;
        if (a->peers[i] && parse_endpoint(a->peers[i], ep)) atp.peers.push_back(ep);
    }
    auto ti = atp.ti;
    // Held across the add: libtorrent may post this torrent's first alerts
    // (its check finished, at once when no file exists yet) before add_torrent
    // returns, and the pump handles alerts only under this lock. A torrent not
    // yet in the map would lose them: one whose check-finished alert was lost
    // never counted a verified byte (quotas) nor charged one to an adapter.
    // Safe: libtorrent's own threads never wait on this lock.
    std::lock_guard<std::mutex> g(s->mu);
    auto h = s->ses->add_torrent(std::move(atp));
#ifdef VG_TEST_HOOKS
    // Test builds only: hold here, inside the window the lock covers, as long
    // as asked (tests/add_race.rs).
    // The process environment (a test sets it while running), not the C
    // runtime's copy taken at start-up.
#ifdef _WIN32
    if (char ms[16] = {}; GetEnvironmentVariableA("VOLTGET_TEST_ADD_STALL_MS", ms, sizeof ms) > 0)
        std::this_thread::sleep_for(std::chrono::milliseconds(std::atoi(ms)));
#else
    // Elsewhere there is one environment, and `getenv` reads it.
    if (const char* ms = std::getenv("VOLTGET_TEST_ADD_STALL_MS"))
        std::this_thread::sleep_for(std::chrono::milliseconds(std::atoi(ms)));
#endif
#endif
    auto st = h.status();
    std::int64_t id = s->next_id++;
    Torrent t;
    t.handle = h;
    t.ti = ti;
    t.status = st;
    t.account_blocks = (a->flags & VG_ADD_ACCOUNT_BLOCKS) != 0;
    auto& placed = s->torrents.emplace(id, std::move(t)).first->second;
    s->by_handle_map[h] = id;
    if (st.has_metadata) placed.handle.save_resume_data(lt::torrent_handle::save_info_dict);
    return id;
    VG_GUARD_END(err, -1)
}

// From the cache: never waits on libtorrent.
int vg_lt_status_get(void* p, std::int64_t id, vg_lt_status* out) {
    auto* s = static_cast<Session*>(p);
    try {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        auto const& st = t->status;
        std::memset(out, 0, sizeof(*out));
        out->state = int(st.state);
        out->paused = (st.flags & lt::torrent_flags::paused) ? 1 : 0;
        out->finished = st.is_finished ? 1 : 0;
        out->seeding = st.is_seeding ? 1 : 0;
        out->has_metadata = st.has_metadata ? 1 : 0;
        out->flushed = t->flushed ? 1 : 0;
        out->moving_storage = st.moving_storage ? 1 : 0;
        unsigned tf = 0;
        if (st.flags & lt::torrent_flags::sequential_download) tf |= VG_TF_SEQUENTIAL;
        if (st.flags & lt::torrent_flags::super_seeding) tf |= VG_TF_SUPER_SEEDING;
        if (st.flags & lt::torrent_flags::share_mode) tf |= VG_TF_SHARE_MODE;
        if (st.flags & lt::torrent_flags::upload_mode) tf |= VG_TF_UPLOAD_MODE;
        if (st.flags & lt::torrent_flags::disable_dht) tf |= VG_TF_NO_DHT;
        if (st.flags & lt::torrent_flags::disable_pex) tf |= VG_TF_NO_PEX;
        if (st.flags & lt::torrent_flags::disable_lsd) tf |= VG_TF_NO_LSD;
        out->tflags = int(tf);
        out->total_wanted = st.total_wanted;
        out->total_wanted_done = st.total_wanted_done;
        out->total_done = st.total_done;
        out->total = st.total;
        out->all_time_download = st.all_time_download;
        out->all_time_upload = st.all_time_upload;
        out->total_failed_bytes = st.total_failed_bytes;
        out->total_redundant_bytes = st.total_redundant_bytes;
        out->net_verified = t->net_verified;
        out->net_failed = t->net_failed;
        out->download_payload_rate = st.download_payload_rate;
        out->upload_payload_rate = st.upload_payload_rate;
        out->num_peers = st.num_peers;
        out->num_seeds = st.num_seeds;
        out->num_complete = st.num_complete;
        out->num_incomplete = st.num_incomplete;
        out->list_seeds = st.list_seeds;
        out->list_peers = st.list_peers;
        out->connect_candidates = st.connect_candidates;
        out->progress_ppm = st.progress_ppm;
        out->distributed_copies = st.distributed_copies;
        out->next_announce_ms = std::chrono::duration_cast<std::chrono::milliseconds>(st.next_announce).count();
        out->seeding_secs = std::chrono::duration_cast<std::chrono::seconds>(st.seeding_duration).count();
        out->active_secs = std::chrono::duration_cast<std::chrono::seconds>(st.active_duration).count();
        out->resume_gen = t->resume_gen;
        out->session_upload = st.total_payload_upload;
        out->session_download = st.total_payload_download;
        std::string error = t->error;
        int code = t->error_code;
        if (error.empty() && st.errc) {
            error = st.errc.message();
            code = st.errc.value();
        }
        out->error_code = code;
        put(out->error, sizeof(out->error), error);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

// Verified bytes per file (whole pieces only), from the cache. Returns the
// number of files, or a negative code.
int vg_lt_file_progress(void* p, std::int64_t id, std::int64_t* out, int cap) {
    auto* s = static_cast<Session*>(p);
    try {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return -VG_NO_SUCH_TORRENT;
        for (std::size_t i = 0; i < t->file_progress.size() && int(i) < cap; ++i) out[i] = t->file_progress[i];
        return int(t->file_progress.size());
    } catch (...) {
        return -VG_NATIVE;
    }
}

// Per local address: verified/failed bytes so far, connections and rate now.
// From the cache. Allocated.
vg_lt_adapter* vg_lt_adapters(void* p, std::int64_t id, std::size_t* count) {
    auto* s = static_cast<Session*>(p);
    *count = 0;
    try {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return nullptr;
        auto* out = alloc_array<vg_lt_adapter>(t->adapters.size());
        std::size_t i = 0;
        for (auto const& [ip, ab] : t->adapters) {
            put(out[i].local_ip, sizeof(out[i].local_ip), ip);
            out[i].verified = ab.verified;
            out[i].failed = ab.failed;
            out[i].redundant = ab.redundant;
            out[i].connections = ab.connections;
            out[i].download_rate = ab.download_rate;
            ++i;
        }
        *count = i;
        return out;
    } catch (...) {
        return nullptr;
    }
}

// Drains up to `cap` events. Returns how many were written.
int vg_lt_events(void* p, vg_lt_event* out, int cap) {
    auto* s = static_cast<Session*>(p);
    try {
        std::lock_guard<std::mutex> g(s->mu);
        int n = 0;
        while (n < cap && !s->events.empty()) {
            out[n++] = s->events.front();
            s->events.pop_front();
        }
        return n;
    } catch (...) {
        return 0;
    }
}

// Blocking. Allocated.
vg_lt_peer* vg_lt_peers(void* p, std::int64_t id, std::size_t* count) {
    auto* s = static_cast<Session*>(p);
    *count = 0;
    try {
        lt::torrent_handle h;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return nullptr;
            h = t->handle;
        }
        std::vector<lt::peer_info> pi;
        h.get_peer_info(pi);
        auto* out = alloc_array<vg_lt_peer>(pi.size());
        std::size_t n = 0;
        for (auto const& x : pi) {
            // Connected peers only, as libtorrent counts them: not an
            // attempt still connecting, nor one whose BitTorrent handshake
            // has not finished (a peer refused under "Require" never gets
            // past it). A web seed has no such handshake.
            bool const web = x.connection_type == lt::peer_info::web_seed || x.connection_type == lt::peer_info::http_seed;
            if ((x.flags & lt::peer_info::connecting) || ((x.flags & lt::peer_info::handshake) && !web)) continue;
            vg_lt_peer& o = out[n++];
            put(o.remote, sizeof(o.remote), endpoint_str(x.remote_endpoint()));
            put(o.local, sizeof(o.local), endpoint_str(x.local_endpoint()));
            put(o.client, sizeof(o.client), x.client);
            o.total_download = x.total_download;
            o.total_upload = x.total_upload;
            o.payload_down_rate = x.payload_down_speed;
            o.payload_up_rate = x.payload_up_speed;
            unsigned f = 0;
            if (x.flags & lt::peer_info::seed) f |= 1u << 0;
            if (x.flags & lt::peer_info::utp_socket) f |= 1u << 1;
            if (x.flags & lt::peer_info::rc4_encrypted) f |= 1u << 2;
            if (x.flags & lt::peer_info::plaintext_encrypted) f |= 1u << 3;
            if (x.flags & lt::peer_info::on_parole) f |= 1u << 4;
            if (x.flags & lt::peer_info::snubbed) f |= 1u << 5;
            if (x.flags & lt::peer_info::interesting) f |= 1u << 6;
            if (x.flags & lt::peer_info::remote_choked) f |= 1u << 7;
            if (x.flags & lt::peer_info::outgoing_connection) f |= 1u << 8;
            if (x.connection_type == lt::peer_info::web_seed || x.connection_type == lt::peer_info::http_seed) f |= 1u << 9;
            o.flags = f;
            o.source = static_cast<unsigned>(static_cast<std::uint8_t>(x.source));
            o.progress_ppm = x.progress_ppm;
            o.hashfails = x.num_hashfails;
        }
        *count = n;
        return out;
    } catch (...) {
        return nullptr;
    }
}

// Blocking. One row per tracker, its endpoints and info hashes folded in.
// Allocated.
vg_lt_tracker* vg_lt_trackers(void* p, std::int64_t id, std::size_t* count) {
    auto* s = static_cast<Session*>(p);
    *count = 0;
    try {
        lt::torrent_handle h;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return nullptr;
            h = t->handle;
        }
        auto ts = h.trackers();
        auto* out = alloc_array<vg_lt_tracker>(ts.size());
        auto const now = lt::clock_type::now();
        std::size_t n = 0;
        for (auto const& ae : ts) {
            vg_lt_tracker& o = out[n++];
            if (ae.url.size() < sizeof(o.url)) {
                put(o.url, sizeof(o.url), ae.url);
            } else {
                o.url[0] = 0;
                o.url_cut = 1;
            }
            o.tier = ae.tier;
            o.verified = ae.verified ? 1 : 0;
            o.source = ae.source;
            o.next_announce_s = -1;
            o.min_announce_s = -1;
            o.scrape_complete = o.scrape_incomplete = o.scrape_downloaded = -1;
            // The next announce is the soonest of the endpoints that work: an
            // endpoint that cannot reach the tracker (IPv6 to an IPv4 address)
            // retries on its own short clock and reaches nothing (D10). Only
            // when none works is the soonest retry the next announce.
            long long next_ok = -1, next_any = -1;
            for (auto const& ep : ae.endpoints) {
                for (auto const& ih : ep.info_hashes) {
                    o.fails = int(ih.fails) > o.fails ? int(ih.fails) : o.fails;
                    o.updating |= ih.updating ? 1 : 0;
                    o.start_sent |= ih.start_sent ? 1 : 0;
                    o.complete_sent |= ih.complete_sent ? 1 : 0;
                    if (ih.next_announce > (lt::time_point32::min)()) {
                        long long secs = std::chrono::duration_cast<std::chrono::seconds>(ih.next_announce - now).count();
                        if (secs < 0) secs = 0;
                        if (next_any < 0 || secs < next_any) next_any = secs;
                        if (ih.fails == 0 && ih.start_sent && (next_ok < 0 || secs < next_ok)) next_ok = secs;
                    }
                    if (ih.min_announce > (lt::time_point32::min)()) {
                        long long secs = std::chrono::duration_cast<std::chrono::seconds>(ih.min_announce - now).count();
                        o.min_announce_s = secs < 0 ? 0 : secs;
                    }
                    if (ih.scrape_complete > o.scrape_complete) o.scrape_complete = ih.scrape_complete;
                    if (ih.scrape_incomplete > o.scrape_incomplete) o.scrape_incomplete = ih.scrape_incomplete;
                    if (ih.scrape_downloaded > o.scrape_downloaded) o.scrape_downloaded = ih.scrape_downloaded;
                    if (ih.fails > 0) {
                        o.failing_endpoints += 1;
                        put(o.last_error, sizeof(o.last_error), ih.last_error ? ih.last_error.message() : ih.message);
                    } else if (ih.start_sent) {
                        o.ok_endpoints += 1;
                        if (!ih.message.empty()) put(o.message, sizeof(o.message), ih.message);
                    }
                }
            }
            o.next_announce_s = next_ok >= 0 ? next_ok : next_any;
        }
        *count = n;
        return out;
    } catch (...) {
        return nullptr;
    }
}

int vg_lt_replace_trackers(void* p, std::int64_t id, const char* const* urls, const int* tiers, std::size_t n, vg_lt_err* err) {
    auto* s = static_cast<Session*>(p);
    VG_GUARD_BEGIN
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        h = t->handle;
    }
    std::vector<lt::announce_entry> v;
    for (std::size_t i = 0; i < n; ++i) {
        if (!urls[i] || !*urls[i]) continue;
        lt::announce_entry ae(urls[i]);
        ae.tier = static_cast<std::uint8_t>(tiers ? tiers[i] : 0);
        v.push_back(std::move(ae));
    }
    h.replace_trackers(v);
    return VG_OK;
    VG_GUARD_END(err, VG_NATIVE)
}

// Simple per-torrent operations (asynchronous in libtorrent).
enum vg_op {
    VG_OP_PAUSE = 1,
    VG_OP_RESUME = 2,
    VG_OP_RECHECK = 3,
    VG_OP_CLEAR_ERROR = 4,
    VG_OP_FLUSH = 5,
    VG_OP_SAVE_RESUME = 6,  // arg: 1 = only if modified
    VG_OP_REANNOUNCE = 7,   // arg: tracker index or -1; arg2: 1 = ignore the minimum interval
    VG_OP_SCRAPE = 8,       // arg: tracker index or -1
    VG_OP_CLEAR_DEADLINES = 9,
    VG_OP_DHT_ANNOUNCE = 10,
};

int vg_lt_op(void* p, std::int64_t id, int op, int arg, int arg2) {
    auto* s = static_cast<Session*>(p);
    try {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        auto& h = t->handle;
        switch (op) {
            case VG_OP_PAUSE: h.pause(); break;
            case VG_OP_RESUME:
                t->error.clear();
                t->error_code = 0;
                h.resume();
                break;
            case VG_OP_RECHECK:
                t->checking = true;
                t->who.clear();
                h.force_recheck();
                break;
            case VG_OP_CLEAR_ERROR:
                t->error.clear();
                t->error_code = 0;
                h.clear_error();
                break;
            case VG_OP_FLUSH:
                t->flushed = false;
                t->flush_waiting = true;
                h.flush_cache();
                break;
            case VG_OP_SAVE_RESUME:
                if (arg == 1)
                    h.save_resume_data(lt::torrent_handle::flush_disk_cache | lt::torrent_handle::save_info_dict | lt::torrent_handle::only_if_modified);
                else
                    h.save_resume_data(lt::torrent_handle::flush_disk_cache | lt::torrent_handle::save_info_dict);
                break;
            case VG_OP_REANNOUNCE:
                h.force_reannounce(0, arg, arg2 ? lt::torrent_handle::ignore_min_interval : lt::reannounce_flags_t{});
                break;
            case VG_OP_SCRAPE:
                if (arg < 0) h.scrape_tracker(); else h.scrape_tracker(arg);
                break;
            case VG_OP_CLEAR_DEADLINES: h.clear_piece_deadlines(); break;
            case VG_OP_DHT_ANNOUNCE: h.force_dht_announce(); break;
            default: return VG_INVALID;
        }
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

int vg_lt_remove(void* p, std::int64_t id, int delete_files) {
    auto* s = static_cast<Session*>(p);
    try {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        // The part file is libtorrent's, never the user's: it always goes.
        lt::remove_flags_t f = lt::session::delete_partfile;
        if (delete_files) f |= lt::session::delete_files;
        s->ses->remove_torrent(t->handle, f);
        s->by_handle_map.erase(t->handle);
        s->torrents.erase(id);
        s->read_done.notify_all();
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

int vg_lt_set_tflags(void* p, std::int64_t id, unsigned flags, unsigned mask) {
    auto* s = static_cast<Session*>(p);
    try {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        lt::torrent_flags_t f{}, m{};
        auto map = [&](unsigned bit, lt::torrent_flags_t lf) {
            if (mask & bit) m |= lf;
            if (flags & bit) f |= lf;
        };
        map(VG_TF_SEQUENTIAL, lt::torrent_flags::sequential_download);
        map(VG_TF_SUPER_SEEDING, lt::torrent_flags::super_seeding);
        map(VG_TF_SHARE_MODE, lt::torrent_flags::share_mode);
        map(VG_TF_UPLOAD_MODE, lt::torrent_flags::upload_mode);
        t->handle.set_flags(f, m);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

int vg_lt_file_priorities(void* p, std::int64_t id, std::uint8_t const* prios, std::size_t n) {
    auto* s = static_cast<Session*>(p);
    try {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        std::vector<lt::download_priority_t> v;
        for (std::size_t i = 0; i < n; ++i) v.push_back(lt::download_priority_t(prios[i] > 7 ? 7 : prios[i]));
        t->handle.prioritize_files(v);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

// Deadlines on pieces [first, last], `step_ms` apart, earliest first.
int vg_lt_piece_deadlines(void* p, std::int64_t id, int first, int last, int step_ms) {
    auto* s = static_cast<Session*>(p);
    try {
        lt::torrent_handle h;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return VG_NO_SUCH_TORRENT;
            h = t->handle;
        }
        for (int i = first; i <= last; ++i) h.set_piece_deadline(lt::piece_index_t(i), (i - first) * step_ms);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

int vg_lt_set_torrent_limits(void* p, std::int64_t id, int download, int upload, int max_conns, int max_uploads) {
    auto* s = static_cast<Session*>(p);
    try {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        t->handle.set_download_limit(download > 0 ? download : -1);
        t->handle.set_upload_limit(upload > 0 ? upload : -1);
        t->handle.set_max_connections(max_conns > 0 ? max_conns : -1);
        t->handle.set_max_uploads(max_uploads > 0 ? max_uploads : -1);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

// What libtorrent holds now for a session setting (an int or a bool), by
// name: proof that what was asked was applied. 0 and *out set, or -1.
int vg_lt_setting_int(void* p, const char* name, std::int64_t* out) {
    auto* s = static_cast<Session*>(p);
    try {
        int const id = name ? lt::setting_by_name(name) : -1;
        if (id < 0) return -1;
        auto const sp = s->ses->get_settings();
        switch (id & lt::settings_pack::type_mask) {
            case lt::settings_pack::int_type_base: *out = sp.get_int(id); return 0;
            case lt::settings_pack::bool_type_base: *out = sp.get_bool(id) ? 1 : 0; return 0;
            default: return -1;
        }
    } catch (...) {
        return -1;
    }
}

// A torrent's own connection and upload-slot limits as libtorrent holds them.
int vg_lt_torrent_counts(void* p, std::int64_t id, int* max_conns, int* max_uploads) {
    auto* s = static_cast<Session*>(p);
    try {
        lt::torrent_handle h;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return VG_NO_SUCH_TORRENT;
            h = t->handle;
        }
        *max_conns = h.max_connections();
        *max_uploads = h.max_uploads();
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

// A torrent's own download and upload rate limits as libtorrent holds them
// (0 or less: none).
int vg_lt_torrent_rates(void* p, std::int64_t id, int* down, int* up) {
    auto* s = static_cast<Session*>(p);
    try {
        lt::torrent_handle h;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return VG_NO_SUCH_TORRENT;
            h = t->handle;
        }
        *down = h.download_limit();
        *up = h.upload_limit();
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

int vg_lt_connect_peer(void* p, std::int64_t id, const char* endpoint) {
    auto* s = static_cast<Session*>(p);
    try {
        lt::tcp::endpoint ep;
        if (!endpoint || !parse_endpoint(endpoint, ep)) return VG_INVALID;
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        t->handle.connect_peer(ep);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

int vg_lt_rename_file(void* p, std::int64_t id, int file, const char* new_name) {
    auto* s = static_cast<Session*>(p);
    try {
        if (!new_name || !*new_name) return VG_INVALID;
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        t->handle.rename_file(lt::file_index_t(file), new_name);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

// Never replaces a file that is already at the destination.
int vg_lt_move_storage(void* p, std::int64_t id, const char* path) {
    auto* s = static_cast<Session*>(p);
    try {
        if (!path || !*path) return VG_INVALID;
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        t->handle.move_storage(path, lt::move_flags_t::fail_if_exist);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

int vg_lt_url_seed(void* p, std::int64_t id, const char* url, int add) {
    auto* s = static_cast<Session*>(p);
    try {
        if (!url || !*url) return VG_INVALID;
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return VG_NO_SUCH_TORRENT;
        if (add) t->handle.add_url_seed(url); else t->handle.remove_url_seed(url);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

// Blocking. Newline-separated web seeds. Allocated.
char* vg_lt_url_seeds(void* p, std::int64_t id) {
    auto* s = static_cast<Session*>(p);
    try {
        lt::torrent_handle h;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return nullptr;
            h = t->handle;
        }
        std::string all;
        for (auto const& u : h.url_seeds()) {
            all += u;
            all += '\n';
        }
        return alloc_cstr(all);
    } catch (...) {
        return nullptr;
    }
}

// The .torrent bytes (once the metadata is known) or the latest resume data.
// Allocated; nullptr when there are none yet.
uint8_t* vg_lt_bytes(void* p, std::int64_t id, int which_resume, std::size_t* len) {
    auto* s = static_cast<Session*>(p);
    *len = 0;
    try {
        std::lock_guard<std::mutex> g(s->mu);
        Torrent* t = s->find(id);
        if (!t) return nullptr;
        std::vector<char> const& v = which_resume ? t->resume : t->torrent_file;
        if (v.empty()) return nullptr;
        return alloc_bytes(v, len);
    } catch (...) {
        return nullptr;
    }
}

// A .torrent file from resume data (which carries the info dict, trackers and
// web seeds). Allocated.
uint8_t* vg_lt_torrent_from_resume(uint8_t const* resume, std::size_t resume_len, std::size_t* len, vg_lt_err* err) {
    VG_GUARD_BEGIN
    *len = 0;
    lt::error_code ec;
    auto atp = lt::read_resume_data({reinterpret_cast<char const*>(resume), std::ptrdiff_t(resume_len)}, ec);
    if (ec) {
        set_err(err, VG_INVALID, ec.message());
        return nullptr;
    }
    if (!atp.ti) {
        set_err(err, VG_NO_METADATA, "no metadata yet");
        return nullptr;
    }
    // The torrent's own root folder name, not VoltGet's flattening.
    atp.renamed_files.clear();
    return alloc_bytes(lt::write_torrent_file_buf(atp, lt::write_flags::allow_missing_piece_layer), len);
    VG_GUARD_END(err, nullptr)
}

// Blocking. Both identities: has_v1/has_v2 say which are set.
int vg_lt_info_hashes(void* p, std::int64_t id, uint8_t* v1, uint8_t* v2, int* has_v1, int* has_v2) {
    auto* s = static_cast<Session*>(p);
    try {
        lt::torrent_handle h;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return VG_NO_SUCH_TORRENT;
            h = t->handle;
        }
        auto ih = h.info_hashes();
        *has_v1 = ih.has_v1() ? 1 : 0;
        *has_v2 = ih.has_v2() ? 1 : 0;
        if (ih.has_v1()) std::memcpy(v1, ih.v1.data(), 20);
        if (ih.has_v2()) std::memcpy(v2, ih.v2.data(), 32);
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

// The engine's file list (padding included), for cross-checking VoltGet's own
// reading. Allocated with each path; free with vg_lt_free_files.
vg_lt_file* vg_lt_files(void* p, std::int64_t id, std::size_t* count) {
    auto* s = static_cast<Session*>(p);
    *count = 0;
    try {
        std::shared_ptr<const lt::torrent_info> ti;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return nullptr;
            ti = t->ti;
        }
        if (!ti) return nullptr;
        auto const& fs = ti->layout();
        auto* out = alloc_array<vg_lt_file>(static_cast<std::size_t>(fs.num_files()));
        for (int i = 0; i < fs.num_files(); ++i) {
            lt::file_index_t f(i);
            std::string path = fs.file_path(f);
#ifdef _WIN32
            for (auto& c : path)
                if (c == '\\') c = '/';
#endif
            out[i].path = alloc_cstr(path);
            out[i].size = fs.file_size(f);
            out[i].pad = fs.pad_file_at(f) ? 1 : 0;
        }
        *count = static_cast<std::size_t>(fs.num_files());
        return out;
    } catch (...) {
        return nullptr;
    }
}

void vg_lt_free_files(vg_lt_file* f, std::size_t n) {
    if (!f) return;
    for (std::size_t i = 0; i < n; ++i) std::free(f[i].path);
    std::free(f);
}

// Blocking. Per piece: bit0 verified, bit1 being downloaded; availability in
// `avail` (peers that have it). Returns the piece count (which may exceed
// `cap`: then nothing is written), or a negative code.
int vg_lt_pieces(void* p, std::int64_t id, uint8_t* state, int* avail, int cap) {
    auto* s = static_cast<Session*>(p);
    try {
        lt::torrent_handle h;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return -VG_NO_SUCH_TORRENT;
            h = t->handle;
        }
        auto st = h.status(lt::torrent_handle::query_pieces);
        int n = st.pieces.size();
        if (n == 0 || n > cap) return n;
        for (int i = 0; i < n; ++i) state[i] = st.pieces.get_bit(lt::piece_index_t(i)) ? 1 : 0;
        for (auto const& pp : h.get_download_queue()) {
            int i = static_cast<int>(pp.piece_index);
            if (i >= 0 && i < n) state[i] |= 2;
        }
        std::vector<int> av;
        h.piece_availability(av);
        for (int i = 0; i < n; ++i) avail[i] = i < int(av.size()) ? av[i] : 0;
        return n;
    } catch (...) {
        return -VG_NATIVE;
    }
}

// Where file `file` lies in the torrent.
int vg_lt_file_span(void* p, std::int64_t id, int file, std::int64_t* offset, std::int64_t* size, int* piece_len, int* pieces) {
    auto* s = static_cast<Session*>(p);
    try {
        std::shared_ptr<const lt::torrent_info> ti;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return VG_NO_SUCH_TORRENT;
            ti = t->ti;
        }
        if (!ti) return VG_NO_METADATA;
        auto const& fs = ti->layout();
        if (file < 0 || file >= fs.num_files()) return VG_INVALID;
        lt::file_index_t const f(file);
        *offset = fs.file_offset(f);
        *size = fs.file_size(f);
        *piece_len = ti->piece_length();
        *pieces = ti->num_pieces();
        return VG_OK;
    } catch (...) {
        return VG_NATIVE;
    }
}

// Blocking. Copies piece `piece` into `out` if the torrent has it, checked
// against its hash and read through libtorrent (which also sees writes not yet
// on disk). Returns its size, 0 if it is not here, or a negative code.
std::int64_t vg_lt_read_piece(void* p, std::int64_t id, int piece, std::uint8_t* out, std::size_t cap, int timeout_ms, vg_lt_err* err) {
    auto* s = static_cast<Session*>(p);
    try {
        std::lock_guard<std::mutex> one(s->one_read);
        lt::torrent_handle h;
        std::shared_ptr<const lt::torrent_info> ti;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return -VG_NO_SUCH_TORRENT;
            h = t->handle;
            ti = t->ti;
        }
        if (!ti || piece < 0 || piece >= ti->num_pieces()) return -VG_INVALID;
        lt::piece_index_t const i(piece);
        if (!h.have_piece(i)) return 0;
        {
            std::lock_guard<std::mutex> g(s->mu);
            Torrent* t = s->find(id);
            if (!t) return -VG_NO_SUCH_TORRENT;
            t->reads[piece] = Torrent::Read{};
        }
        h.read_piece(i);
        std::unique_lock<std::mutex> g(s->mu);
        auto arrived = [&] {
            Torrent* t = s->find(id);
            if (!t) return true;
            auto it = t->reads.find(piece);
            return it == t->reads.end() || it->second.done;
        };
        bool const answered = s->read_done.wait_for(g, std::chrono::milliseconds(timeout_ms), arrived);
        Torrent* t = s->find(id);
        if (!t) return -VG_NO_SUCH_TORRENT;
        auto it = t->reads.find(piece);
        if (it == t->reads.end()) return -VG_IO;
        Torrent::Read r = std::move(it->second);
        t->reads.erase(it);
        if (!answered || !r.done) return -VG_TIMEOUT;
        if (!r.error.empty()) {
            set_err(err, VG_IO, r.error);
            return -VG_IO;
        }
        if (r.data.size() > cap) return -VG_INVALID;
        std::memcpy(out, r.data.data(), r.data.size());
        return std::int64_t(r.data.size());
    } catch (std::exception const& e) {
        set_err(err, VG_NATIVE, e.what());
        return -VG_NATIVE;
    } catch (...) {
        return -VG_NATIVE;
    }
}

// Creates a .torrent for the file or folder at `root`. Blocking, cancellable,
// reports progress. The files are only read. Allocated.
// The disk the Creator hashes through: libtorrent's own, except that once
// cancelled every hash asked of it fails at once (operation_aborted), so
// set_piece_hashes stops through its own error path: it aborts the disk, waits
// for the hashes in flight and returns the error. Throwing from its progress
// callback instead unwinds past hash jobs still running in the disk threads,
// which then use the freed hash state and file list (an access violation).
struct CancellableDisk final : lt::disk_interface {
    CancellableDisk(lt::io_context& ios, std::unique_ptr<lt::disk_interface> inner, int const* cancel)
        : ios_(ios), inner_(std::move(inner)), cancel_(cancel) {}

    bool cancelled() const {
        return cancel_ && *static_cast<int const volatile*>(cancel_) != 0;
    }
    static lt::storage_error aborted() {
        lt::storage_error e{boost::asio::error::make_error_code(boost::asio::error::operation_aborted)};
        e.operation = lt::operation_t::file_read;
        return e;
    }

    lt::storage_holder new_torrent(lt::storage_params const& p, std::shared_ptr<void> const& t) override {
        return inner_->new_torrent(p, t);
    }
    void remove_torrent(lt::storage_index_t s) override { inner_->remove_torrent(s); }
    void async_read(lt::storage_index_t s, lt::peer_request const& r, std::function<void(lt::disk_buffer_holder, lt::storage_error const&)> h,
                    lt::disk_job_flags_t f) override {
        inner_->async_read(s, r, std::move(h), f);
    }
    bool async_write(lt::storage_index_t s, lt::peer_request const& r, char const* buf, std::shared_ptr<lt::disk_observer> o,
                     std::function<void(lt::storage_error const&)> h, lt::disk_job_flags_t f) override {
        return inner_->async_write(s, r, buf, std::move(o), std::move(h), f);
    }
    void async_hash(lt::storage_index_t s, lt::piece_index_t piece, lt::span<lt::sha256_hash> v2, lt::disk_job_flags_t f,
                    std::function<void(lt::piece_index_t, lt::sha1_hash const&, lt::storage_error const&)> h) override {
        if (cancelled()) {
            boost::asio::post(ios_, [h = std::move(h), piece] { h(piece, lt::sha1_hash(), aborted()); });
            return;
        }
        inner_->async_hash(s, piece, v2, f, std::move(h));
    }
    void async_hash2(lt::storage_index_t s, lt::piece_index_t piece, int offset, lt::disk_job_flags_t f,
                     std::function<void(lt::piece_index_t, lt::sha256_hash const&, lt::storage_error const&)> h) override {
        if (cancelled()) {
            boost::asio::post(ios_, [h = std::move(h), piece] { h(piece, lt::sha256_hash(), aborted()); });
            return;
        }
        inner_->async_hash2(s, piece, offset, f, std::move(h));
    }
    void async_move_storage(lt::storage_index_t s, std::string p, lt::move_flags_t f,
                            std::function<void(lt::status_t, std::string const&, lt::storage_error const&)> h) override {
        inner_->async_move_storage(s, std::move(p), f, std::move(h));
    }
    void async_release_files(lt::storage_index_t s, std::function<void()> h) override { inner_->async_release_files(s, std::move(h)); }
    void async_check_files(lt::storage_index_t s, lt::add_torrent_params const* rd, lt::aux::vector<std::string, lt::file_index_t> links,
                           std::function<void(lt::status_t, lt::storage_error const&)> h) override {
        inner_->async_check_files(s, rd, std::move(links), std::move(h));
    }
    void async_stop_torrent(lt::storage_index_t s, std::function<void()> h) override { inner_->async_stop_torrent(s, std::move(h)); }
    void async_rename_file(lt::storage_index_t s, lt::file_index_t i, std::string name,
                           std::function<void(std::string const&, lt::file_index_t, lt::storage_error const&)> h) override {
        inner_->async_rename_file(s, i, std::move(name), std::move(h));
    }
    void async_delete_files(lt::storage_index_t s, lt::remove_flags_t o, std::function<void(lt::storage_error const&)> h) override {
        inner_->async_delete_files(s, o, std::move(h));
    }
    void async_set_file_priority(lt::storage_index_t s, lt::aux::vector<lt::download_priority_t, lt::file_index_t> prio,
                                 std::function<void(lt::storage_error const&, lt::aux::vector<lt::download_priority_t, lt::file_index_t>)> h) override {
        inner_->async_set_file_priority(s, std::move(prio), std::move(h));
    }
    void async_clear_piece(lt::storage_index_t s, lt::piece_index_t i, std::function<void(lt::piece_index_t)> h) override {
        inner_->async_clear_piece(s, i, std::move(h));
    }
    void update_stats_counters(lt::counters& c) const override { inner_->update_stats_counters(c); }
    std::vector<lt::open_file_state> get_status(lt::storage_index_t s) const override { return inner_->get_status(s); }
    void abort(bool wait) override { inner_->abort(wait); }
    void submit_jobs() override { inner_->submit_jobs(); }
    void settings_updated() override { inner_->settings_updated(); }

private:
    lt::io_context& ios_;
    std::unique_ptr<lt::disk_interface> inner_;
    int const* cancel_;
};

uint8_t* vg_lt_create(vg_lt_create_params const* c, std::size_t* len, vg_lt_err* err) {
    VG_GUARD_BEGIN
    *len = 0;
    if (!c->root || !*c->root) {
        set_err(err, VG_INVALID, "nothing to share");
        return nullptr;
    }
    lt::create_flags_t flags{};
    if (c->v1_only) flags |= lt::create_torrent::v1_only;
    if (c->v2_only) flags |= lt::create_torrent::v2_only;
    auto files = lt::list_files(c->root, flags);
    if (files.empty()) {
        set_err(err, VG_INVALID, "there is nothing in it to share");
        return nullptr;
    }
    lt::create_torrent t(std::move(files), c->piece_size, flags);
    for (std::size_t i = 0; i < c->ntrackers; ++i)
        if (c->trackers[i] && *c->trackers[i]) t.add_tracker(c->trackers[i], c->tracker_tiers ? c->tracker_tiers[i] : 0);
    for (std::size_t i = 0; i < c->nseeds; ++i)
        if (c->url_seeds[i] && *c->url_seeds[i]) t.add_url_seed(c->url_seeds[i]);
    if (c->comment && *c->comment) t.set_comment(c->comment);
    if (c->creator && *c->creator) t.set_creator(c->creator);
    t.set_priv(c->private_flag != 0);
    if (c->total_pieces) *c->total_pieces = t.num_pieces();
    std::string const parent = [&] {
        std::string r = c->root;
        while (!r.empty() && (r.back() == '\\' || r.back() == '/')) r.pop_back();
        auto cut = r.find_last_of("\\/");
        return cut == std::string::npos ? std::string(".") : r.substr(0, cut);
    }();
    lt::error_code ec;
    int const* cancel = c->cancel;
    auto disk = [cancel](lt::io_context& ios, lt::settings_interface const& s, lt::counters& cnt) -> std::unique_ptr<lt::disk_interface> {
        return std::make_unique<CancellableDisk>(ios, lt::default_disk_io_constructor(ios, s, cnt), cancel);
    };
    lt::settings_pack sett;
    // Never thrown through: a cancel makes the disk fail every hash (above).
    lt::set_piece_hashes(t, parent, sett, disk, [&](lt::piece_index_t pi) {
        if (c->progress_pieces) *c->progress_pieces = static_cast<int>(pi) + 1;
    }, ec);
    if (cancel && *static_cast<int const volatile*>(cancel) != 0) {
        set_err(err, VG_TIMEOUT, "cancelled");
        return nullptr;
    }
    if (ec) {
        set_err(err, VG_IO, ec.message());
        return nullptr;
    }
    return alloc_bytes(t.generate_buf(), len);
    VG_GUARD_END(err, nullptr)
}

// Reads a .torrent the way an add would, without a session: its identities,
// its file count (padding left out) and its total size (padding left out).
int vg_lt_parse_torrent(uint8_t const* buf, std::size_t n, uint8_t* v1, uint8_t* v2, int* has_v1, int* has_v2,
                        std::int64_t* files, std::int64_t* total, vg_lt_err* err) {
    VG_GUARD_BEGIN
    lt::load_torrent_limits limits;
    limits.max_buffer_size = 32 * 1024 * 1024;
    limits.max_pieces = 0x200000;
    limits.max_decode_depth = 64;
    auto atp = lt::load_torrent_buffer({reinterpret_cast<char const*>(buf), std::ptrdiff_t(n)}, limits);
    if (!atp.ti || !atp.ti->is_valid()) {
        set_err(err, VG_INVALID, "not a torrent");
        return VG_INVALID;
    }
    auto ih = atp.ti->info_hashes();
    *has_v1 = ih.has_v1() ? 1 : 0;
    *has_v2 = ih.has_v2() ? 1 : 0;
    if (ih.has_v1()) std::memcpy(v1, ih.v1.data(), 20);
    if (ih.has_v2()) std::memcpy(v2, ih.v2.data(), 32);
    auto const& fs = atp.ti->layout();
    std::int64_t count = 0, size = 0;
    for (auto i : fs.file_range()) {
        if (fs.pad_file_at(i)) continue;
        ++count;
        size += fs.file_size(i);
    }
    *files = count;
    *total = size;
    return VG_OK;
    VG_GUARD_END(err, VG_NATIVE)
}

}  // extern "C"

#ifdef VG_TEST_HOOKS
// Test builds only: sessions started in this process, and how many of them
// started before the adapter-list API was loaded (load_network_apis).
extern "C" void vg_lt_test_session_starts(int* started, int* early) {
    *started = sessions_started.load();
    *early = sessions_started_early.load();
}

// Test builds only: the attribution rules above driven with peer lists made up
// here (no session, no sockets, no timing). 0, or the number of the first rule
// broken, with why.
extern "C" int vg_lt_attribution_selftest(char* why, std::size_t cap) {
    auto fail = [&](int n, char const* msg) {
        put(why, cap, msg);
        return n;
    };
    using PS = Session::PeerSeen;
    auto addr = [](char const* a) { return lt::make_address(a); };
    lt::address const none = lt::address_v4();  // 0.0.0.0: still being made
    std::string const r1 = "10.9.9.1:6881", r2 = "10.9.9.2:6881", r3 = "10.9.9.3:6881";
    {
        // 1. A connection still being made is no adapter; once its address is
        //    known, the bytes held for it go there, and nowhere else.
        Torrent t;
        Session::learn_from(t, {PS{r1, none, 0}});
        if (t.local_of.count(r1)) return fail(1, "an unspecified local address was kept as a connection's adapter");
        Session::charge(t, r1, 16384, true);
        Session::learn_from(t, {PS{r1, addr("127.0.0.2"), 0}});
        if (t.adapters["127.0.0.2"].verified != 16384 || !t.unresolved.empty())
            return fail(1, "bytes held for a connection were not credited to its adapter exactly once when its address was known");
        if (t.adapters.count("0.0.0.0")) return fail(1, "an adapter named 0.0.0.0 exists");
    }
    {
        // 2. Looked up again while unknown; not once it is known.
        // One fetch, as the session has (the list it gives changes between calls).
        Torrent t;
        int calls = 0;
        std::vector<PS> list = {PS{r2, none, 0}};
        auto fetch = [&](std::vector<PS>& out) {
            ++calls;
            out = list;
            return true;
        };
        Session::learn_local_with(t, r2, fetch);
        list = {PS{r2, addr("127.0.0.3"), 0}};
        Session::learn_local_with(t, r2, fetch);
        if (calls != 2 || t.local_of[r2] != "127.0.0.3") return fail(2, "a connection still unknown was not looked up again");
        list = {};
        Session::learn_local_with(t, r2, fetch);
        if (calls != 2) return fail(2, "a known connection was looked up again");
    }
    {
        // 3. A list that no longer names a closed connection keeps what was
        //    learned of it: its blocks judged later are credited to its adapter.
        Torrent t;
        Session::apply_peer_list(t, {PS{r3, addr("127.0.0.2"), 1000}});
        Session::apply_peer_list(t, {});
        Session::charge(t, r3, 32768, true);
        Session::charge(t, r3, 16384, false);
        if (t.adapters["127.0.0.2"].verified != 32768 || t.adapters["127.0.0.2"].failed != 16384 || !t.unresolved.empty())
            return fail(3, "a closed connection's later verdicts were not credited to its adapter");
        if (t.adapters["127.0.0.2"].connections != 0) return fail(3, "a closed connection still counted as connected");
    }
    {
        // 4. No double counting: bytes held then resolved, and lists repeated,
        //    credit each byte once; connections are counted per list, not summed.
        Torrent t;
        Session::charge(t, r1, 16384, true);
        for (int i = 0; i < 3; ++i) Session::apply_peer_list(t, {PS{r1, addr("127.0.0.2"), 500}, PS{r2, none, 0}});
        Session::charge(t, r1, 16384, true);
        auto const& a = t.adapters["127.0.0.2"];
        if (a.verified != 32768) return fail(4, "a byte was credited more than once (or lost)");
        if (a.connections != 1 || a.download_rate != 500) return fail(4, "connections or rates summed over lists");
        long long total = 0;
        for (auto const& [ip, ab] : t.adapters) total += ab.verified;
        if (total != 32768) return fail(4, "verified bytes credited to more than one adapter");
    }
    {
        // 5. (Audit run 3, lead voltget-torrent-lt/shim:Torrent.local_of:
        //    unbounded-remote-endpoint-map.) Peers that keep coming back from
        //    new endpoints do not grow what is learned without bound: 20,000
        //    connections, each seen once and gone, leave a bounded map. What a
        //    block still waiting for its verdict needs is kept, and so is a
        //    connection still open.
        Torrent t;
        std::string const waiting = "10.7.0.1:6881";
        Session::apply_peer_list(t, {PS{waiting, addr("127.0.0.4"), 0}});
        t.who[7][0] = waiting;
        std::string last;
        for (int i = 0; i < 20000; ++i) {
            last = "10.8." + std::to_string(i / 250) + "." + std::to_string(i % 250 + 1) + ":" + std::to_string(40000 + i % 20000);
            Session::apply_peer_list(t, {PS{last, addr("127.0.0.2"), 0}});
        }
        if (t.local_of.size() > 5000) return fail(5, "every endpoint a peer ever came from is still kept");
        if (t.local_of[waiting] != "127.0.0.4") return fail(5, "a connection a block still waits on was forgotten");
        if (t.local_of[last] != "127.0.0.2") return fail(5, "a connection still open was forgotten");
    }
    return 0;
}
#endif
