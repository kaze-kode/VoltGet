// SPDX-License-Identifier: AGPL-3.0-only
//! The Core's downloads, with an index of where they are saved.
//!
//! Adding a download must not take a name another download already has
//! (`report.pdf` taken makes it `report (1).pdf`). Asking every download for
//! its destination on every add made adding N downloads cost N² (Program 06:
//! 29 s for 20,000, 71 % of it rebuilding that list). The index answers "is
//! this destination taken?" at once.
//!
//! The index is never trusted beyond what this type can see: adding and
//! removing a download keep it up to date, and any in-place change of a
//! download (`get_mut`, `values_mut`) may change its destination, so it drops
//! the index, which the next question rebuilds from the downloads themselves.
//! The map is private, so nothing outside this module can change a download
//! without going through one of those.

use std::collections::btree_map::ValuesMut;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::{path_key, DownloadId, JobRecord};

#[derive(Default)]
pub(crate) struct Jobs {
    map: BTreeMap<DownloadId, JobRecord>,
    /// How many downloads use each destination, by `path_key`. `None` until
    /// asked for, and again after any in-place change.
    destinations: Option<HashMap<String, usize>>,
    /// How many times the index was built from the downloads.
    #[cfg(test)]
    rebuilds: usize,
}

impl Jobs {
    pub(crate) fn new(map: BTreeMap<DownloadId, JobRecord>) -> Self {
        Self { map, ..Self::default() }
    }

    pub(crate) fn get_mut(&mut self, id: &DownloadId) -> Option<&mut JobRecord> {
        self.destinations = None;
        self.map.get_mut(id)
    }

    pub(crate) fn values_mut(&mut self) -> ValuesMut<'_, DownloadId, JobRecord> {
        self.destinations = None;
        self.map.values_mut()
    }

    pub(crate) fn insert(&mut self, id: DownloadId, job: JobRecord) -> Option<JobRecord> {
        if let Some(index) = &mut self.destinations {
            *index.entry(path_key(&job.destination)).or_default() += 1;
        }
        let replaced = self.map.insert(id, job);
        if let Some(old) = &replaced {
            self.forget(&old.destination);
        }
        replaced
    }

    pub(crate) fn remove(&mut self, id: &DownloadId) -> Option<JobRecord> {
        let removed = self.map.remove(id);
        if let Some(old) = &removed {
            self.forget(&old.destination);
        }
        removed
    }

    /// Every download's destination, by `path_key`, with how many use it.
    pub(crate) fn destinations(&mut self) -> &HashMap<String, usize> {
        #[cfg(test)]
        if self.destinations.is_none() {
            self.rebuilds += 1;
        }
        let map = &self.map;
        self.destinations.get_or_insert_with(|| {
            let mut index: HashMap<String, usize> = HashMap::with_capacity(map.len());
            for job in map.values() {
                *index.entry(path_key(&job.destination)).or_default() += 1;
            }
            index
        })
    }

    fn forget(&mut self, destination: &Path) {
        let Some(index) = &mut self.destinations else { return };
        let key = path_key(destination);
        match index.get_mut(&key) {
            Some(n) if *n > 1 => *n -= 1,
            Some(_) => {
                index.remove(&key);
            }
            // Not what the index says: never answer from it again until rebuilt.
            None => self.destinations = None,
        }
    }
}

impl std::ops::Deref for Jobs {
    type Target = BTreeMap<DownloadId, JobRecord>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl<'a> IntoIterator for &'a Jobs {
    type Item = (&'a DownloadId, &'a JobRecord);
    type IntoIter = std::collections::btree_map::Iter<'a, DownloadId, JobRecord>;

    fn into_iter(self) -> Self::IntoIter {
        self.map.iter()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::batch::BatchRequest;
    use crate::{CoreConfig, CreateDownloadRequest, VoltGetCore};

    struct Lib {
        core: VoltGetCore,
        dir: PathBuf,
    }

    impl Lib {
        async fn start(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("voltget-jobs-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("downloads")).unwrap();
            Self { core: Self::open(&dir).await, dir }
        }

        async fn open(dir: &Path) -> VoltGetCore {
            let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
            cfg.schedule_ticks = false;
            cfg.network_probe = Some(Arc::new(|| true));
            VoltGetCore::start(cfg).await.unwrap()
        }

        /// A download that is not started, named `name` in the default folder.
        async fn add(&self, name: &str) -> DownloadId {
            let mut req = CreateDownloadRequest::new(format!("https://files.example.invalid/x/{name}"), "");
            req.file_name = Some(name.to_string());
            req.start_immediately = false;
            self.core.create_download(req).await.unwrap()
        }

        async fn name_of(&self, id: DownloadId) -> String {
            let inner = self.core.state.inner.lock().await;
            inner.jobs[&id].destination.file_name().unwrap().to_string_lossy().into_owned()
        }

        /// The index, as the next add would read it, against a count made
        /// from the downloads themselves.
        async fn index_is_exact(&self) {
            let mut inner = self.core.state.inner.lock().await;
            let mut counted: HashMap<String, usize> = HashMap::new();
            for job in inner.jobs.values() {
                *counted.entry(path_key(&job.destination)).or_default() += 1;
            }
            assert_eq!(inner.jobs.destinations(), &counted);
        }

        async fn stop(self) {
            self.core.shutdown().await.unwrap();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The index after adds, removals and in-place changes is exactly what
    /// the downloads say: never a stale answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_index_is_what_the_downloads_say_after_every_kind_of_change() {
        let lib = Lib::start("exact").await;
        let mut ids = Vec::new();
        for i in 0..40 {
            ids.push(lib.add(&format!("file-{}.bin", i % 7)).await);
            lib.index_is_exact().await;
        }
        {
            let mut inner = lib.core.state.inner.lock().await;
            let dir = inner.jobs[&ids[0]].destination.parent().unwrap().to_path_buf();
            inner.jobs.get_mut(&ids[3]).unwrap().destination = dir.join("moved.bin");
            for job in inner.jobs.values_mut().take(5) {
                job.destination.set_file_name("renamed-in-place.bin");
            }
            inner.jobs.remove(&ids[10]);
            inner.jobs.remove(&ids[11]);
        }
        lib.index_is_exact().await;
        lib.add("moved.bin").await;
        lib.index_is_exact().await;
        lib.stop().await;
    }

    /// A rename or a new category changes a download's destination in
    /// place; the next add must see the new name taken and the old one free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_destination_changed_in_place_is_taken_at_the_next_add() {
        let lib = Lib::start("in-place").await;
        let a = lib.add("a.bin").await;
        lib.add("c.bin").await; // the index is built and in use
        {
            let mut inner = lib.core.state.inner.lock().await;
            let job = inner.jobs.get_mut(&a).unwrap();
            job.destination.set_file_name("b.bin");
        }
        let b2 = lib.add("b.bin").await;
        assert_eq!(lib.name_of(b2).await, "b (1).bin");
        let a2 = lib.add("a.bin").await;
        assert_eq!(lib.name_of(a2).await, "a.bin", "the old name is free again");
        lib.stop().await;
    }

    /// Windows names ignore case: `Report.PDF` takes `report.pdf`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_name_is_taken_whatever_its_case() {
        let lib = Lib::start("case").await;
        lib.add("Report.PDF").await;
        let second = lib.add("report.pdf").await;
        assert_eq!(lib.name_of(second).await, "report (1).pdf");
        lib.stop().await;
    }

    /// Two downloads can end up with one destination (a restored backup, an
    /// old store); the name stays taken until neither has it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_name_stays_taken_while_any_download_has_it() {
        let lib = Lib::start("count").await;
        let x = lib.add("x.bin").await;
        let y = lib.add("y.bin").await;
        {
            let mut inner = lib.core.state.inner.lock().await;
            let dest = inner.jobs[&x].destination.clone();
            inner.jobs.get_mut(&y).unwrap().destination = dest;
            let _ = inner.jobs.destinations();
            inner.jobs.remove(&x);
        }
        let z = lib.add("x.bin").await;
        assert_eq!(lib.name_of(z).await, "x (1).bin", "y still has x.bin");
        {
            let mut inner = lib.core.state.inner.lock().await;
            inner.jobs.remove(&y);
            inner.jobs.remove(&z);
        }
        let w = lib.add("x.bin").await;
        assert_eq!(lib.name_of(w).await, "x.bin");
        lib.stop().await;
    }

    /// The names taken survive a restart: the index is rebuilt from the
    /// store, never assumed empty.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_name_taken_before_a_restart_is_taken_after_it() {
        let lib = Lib::start("restart").await;
        lib.add("kept.iso").await;
        lib.core.shutdown().await.unwrap();
        let core = Lib::open(&lib.dir).await;
        let lib = Lib { core, dir: lib.dir };
        let again = lib.add("kept.iso").await;
        assert_eq!(lib.name_of(again).await, "kept (1).iso");
        lib.stop().await;
    }

    /// Batches added at the same time never share a name.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batches_added_at_once_never_share_a_name() {
        let lib = Lib::start("concurrent").await;
        // Different addresses (a batch skips one it already has), one file name.
        let batch = |k: u32| {
            let text: String = (0..50).map(|i| format!("https://h{i}.example.invalid/{k}/same.zip\n")).collect();
            BatchRequest { text, destination_dir: String::new(), queue: None, category: None, start: false, stream_lines: Vec::new(), patterns: false, browser: Vec::new(), policy: None }
        };
        let (a, b, c, d) = tokio::join!(lib.core.create_batch(batch(1)), lib.core.create_batch(batch(2)), lib.core.create_batch(batch(3)), lib.core.create_batch(batch(4)));
        for r in [a, b, c, d] {
            r.unwrap();
        }
        let inner = lib.core.state.inner.lock().await;
        let keys: std::collections::HashSet<String> = inner.jobs.values().map(|j| path_key(&j.destination)).collect();
        assert_eq!(keys.len(), inner.jobs.len(), "every download has a name of its own");
        assert_eq!(inner.jobs.len(), 200);
        drop(inner);
        lib.stop().await;
    }

    /// The cost found in Program 06: every add rebuilt the list of every
    /// download's destination. Adding is now answered from the index, built
    /// once, however many downloads are added.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adding_downloads_does_not_rebuild_the_index_each_time() {
        let lib = Lib::start("complexity").await;
        for round in 0..3 {
            let text: String = (0..500).map(|i| format!("https://h.example.invalid/{round}/f-{i}.bin\n")).collect();
            lib.core
                .create_batch(BatchRequest { text, destination_dir: String::new(), queue: None, category: None, start: false, stream_lines: Vec::new(), patterns: false, browser: Vec::new(), policy: None })
                .await
                .unwrap();
        }
        let inner = lib.core.state.inner.lock().await;
        assert_eq!(inner.jobs.len(), 1500);
        assert_eq!(inner.jobs.rebuilds, 1, "1,500 adds built the index {} times", inner.jobs.rebuilds);
        drop(inner);
        lib.stop().await;
    }
}
