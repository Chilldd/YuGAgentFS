//! 去重事件只保存范围标识和数值，不持久化文件路径、指纹或物理地址。
use super::{DedupPlan, execute::protect, scan::ScanRoot, union_bytes};
use crate::{
    CancelToken, Result,
    stats::{FileExtentSummary, StatsConfig, now_utc_ms, query_file_extents_with_cluster},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
};
use windows::Win32::{
    Foundation::FILETIME,
    System::{ProcessStatus::*, Threading::*},
};

#[derive(Default)]
struct Usage {
    cpu: Option<u64>,
    io: Option<IO_COUNTERS>,
    peak: Option<usize>,
}
fn usage() -> Usage {
    let (mut a, mut b, mut k, mut u) = Default::default();
    let ticks = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) + t.dwLowDateTime as u64;
    let mut io = IO_COUNTERS::default();
    let mut mem = PROCESS_MEMORY_COUNTERS::default();
    // 当前进程伪句柄无需关闭，计数器均为进程级。
    unsafe {
        let h = GetCurrentProcess();
        Usage {
            cpu: GetProcessTimes(h, &mut a, &mut b, &mut k, &mut u)
                .ok()
                .map(|_| ticks(k) + ticks(u)),
            io: GetProcessIoCounters(h, &mut io).ok().map(|_| io),
            peak: GetProcessMemoryInfo(h, &mut mem, size_of::<PROCESS_MEMORY_COUNTERS>() as u32)
                .ok()
                .map(|_| mem.PeakWorkingSetSize),
        }
    }
}

#[derive(Default)]
struct Capacity {
    id: Option<String>,
    free: Option<u64>,
    host: Option<u64>,
    error: Option<&'static str>,
}
fn capacity(root: &ScanRoot) -> Capacity {
    match crate::volume::check_volume_capacity(&root.path, 0) {
        Ok(c) if c.volume_guid.as_deref() == Some(&root.expected_volume) => Capacity {
            id: c.volume_id,
            free: c.volume_free_bytes,
            host: c.host_allocated_bytes,
            error: None,
        },
        Ok(_) => Capacity {
            error: Some("VOLUME_CHANGED"),
            ..Default::default()
        },
        Err(e) => Capacity {
            error: Some(e.code),
            ..Default::default()
        },
    }
}
fn delta(a: Option<u64>, b: Option<u64>) -> Option<i64> {
    i64::try_from(b? as i128 - a? as i128).ok()
}
#[derive(Default)]
pub(super) struct Samples {
    pub enabled: bool,
    pub project: Option<String>,
    pub full_candidates: usize,
    start: Usage,
    before: BTreeMap<String, Capacity>,
    data: Value,
}
impl Samples {
    pub fn new() -> Self {
        let enabled = StatsConfig::from_env().is_ok_and(|c| c.enabled);
        Self {
            enabled,
            start: if enabled { usage() } else { Usage::default() },
            data: json!({}),
            ..Default::default()
        }
    }
    pub fn start(&mut self, roots: &[ScanRoot]) {
        if !self.enabled {
            return;
        }
        let started = now_utc_ms();
        let mut ids: Vec<_> = roots.iter().map(|r| &r.workspace_id).collect();
        ids.sort();
        if let Some(first) = roots.first()
            && roots.iter().all(|r| r.project == first.project)
        {
            self.project = first.project.clone();
        }
        for root in roots {
            self.before
                .entry(root.volume.clone())
                .or_insert_with(|| capacity(root));
        }
        self.data = json!({
            "workspaceIds":ids, "sampleStartedUtcMs":started,
            "volumes":self.before.keys().collect::<Vec<_>>(),
            "managedVolumeIds":self.before.values().filter_map(|v|v.id.as_ref()).collect::<Vec<_>>()
        });
    }

    pub fn measure(
        &mut self,
        plan: &DedupPlan,
        roots: &[ScanRoot],
        updated_extents: &HashMap<PathBuf, FileExtentSummary>,
        cancel: &CancelToken,
    ) {
        let touched: HashSet<_> = plan
            .execution
            .iter()
            .flat_map(|e| &e.ranges)
            .map(|r| &r.target)
            .collect();
        let mut ext_buf = vec![0u64; 8192];
        let mut samples = Vec::new();
        let mut current = Some(0u64);
        for v in &plan.volume_estimates {
            let Some(root) = roots.iter().find(|r| r.volume == v.volume) else {
                current = None;
                continue;
            };
            let before = &self.before[&v.volume];
            let mut ranges = Vec::new();
            let mut extents = Vec::new();
            let mut error = None;
            let mut mapped = 0;
            let total = plan.files.iter().filter(|f| f.volume == v.volume).count();
            let mut unallocated_before = 0;
            let mut unallocated_after = 0;
            let mut original = Vec::new();
            for f in plan.files.iter().filter(|f| f.volume == v.volume) {
                if f.mappings.is_empty() {
                    continue;
                }
                if !f.mapping_complete {
                    error = Some("INCOMPLETE_MAPPING");
                    continue;
                }
                original.push(f.mappings.len());
                let holes = f
                    .mappings
                    .iter()
                    .filter(|r| r.lcn < 0)
                    .map(|r| r.clusters)
                    .sum::<u64>();
                unallocated_before += holes;
                if touched.contains(&f.path) {
                    if let Some(m) = updated_extents.get(&f.path) {
                        if m.mapping_complete {
                            unallocated_after += m.unallocated_or_delayed_clusters;
                            extents.push(m.mappings.len());
                            ranges.extend(
                                m.mappings
                                    .iter()
                                    .filter(|r| r.lcn >= 0)
                                    .map(|r| (r.lcn as u64, r.lcn as u64 + r.clusters)),
                            );
                        } else {
                            error = Some("INCOMPLETE_MAPPING");
                            break;
                        }
                    } else {
                        let result = cancel.check().and_then(|_| {
                            let r = roots
                                .iter()
                                .find(|r| r.workspace_id == f.workspace_id)
                                .ok_or_else(|| crate::unsafe_path("范围变化"))?;
                            query_file_extents_with_cluster(
                                &protect(f, r, false)?.file,
                                f.cluster_bytes,
                                &mut ext_buf,
                            )
                        });
                        match result {
                            Ok(m) if m.mapping_complete => {
                                unallocated_after += m.unallocated_or_delayed_clusters;
                                extents.push(m.mappings.len());
                                ranges.extend(
                                    m.mappings
                                        .iter()
                                        .filter(|r| r.lcn >= 0)
                                        .map(|r| (r.lcn as u64, r.lcn as u64 + r.clusters)),
                                );
                            }
                            Ok(_) => {
                                error = Some("INCOMPLETE_MAPPING");
                                break;
                            }
                            Err(e) => {
                                error = Some(e.code);
                                break;
                            }
                        }
                    }
                } else {
                    unallocated_after += holes;
                    extents.push(f.mappings.len());
                    ranges.extend(
                        f.mappings
                            .iter()
                            .filter(|r| r.lcn >= 0)
                            .map(|r| (r.lcn as u64, r.lcn as u64 + r.clusters)),
                    );
                }
                mapped += 1;
            }
            original.sort_unstable();
            extents.sort_unstable();
            let percentile = |p: usize| extents.get(extents.len().saturating_sub(1) * p / 100);
            let complete = plan.summary.complete
                && error.is_none()
                && !roots.iter().any(|r| r.active)
                && v.unknown_mapping_bytes == 0;
            let union = union_bytes(&ranges) * v.cluster_bytes;
            let shared = complete
                .then(|| ranges.iter().map(|(s, e)| e - s).sum::<u64>() * v.cluster_bytes - union);
            current = current.zip(shared).map(|(a, b)| a + b);
            let after = capacity(root);
            let measured = complete && plan.execute;
            let physical_delta = measured
                .then(|| delta(Some(v.mapped_union_bytes), Some(union)))
                .flatten();
            let delayed_delta = measured
                .then(|| {
                    delta(
                        Some(unallocated_before * v.cluster_bytes),
                        Some(unallocated_after * v.cluster_bytes),
                    )
                })
                .flatten();
            samples.push(json!({"volume":v.volume,"files":total,"mappedFiles":mapped,"error":error,
                "capacityError":before.error.or(after.error),"measurementComplete":complete,
                "extentBeforeMax":original.last(),"extentBeforeP50":original.get(original.len().saturating_sub(1)*50/100),
                "extentBeforeP95":original.get(original.len().saturating_sub(1)*95/100),
                "extentP50":percentile(50),"extentP95":percentile(95),"extentMax":extents.last(),
                "mappedSharedBytes":shared,"mappedPhysicalDeltaBytes":physical_delta,
                "unallocatedOrDelayedDeltaBytes":delayed_delta,
                "volumeFreeDeltaBytes":delta(before.free,after.free),"hostAllocatedDeltaBytes":delta(before.host,after.host)}));
        }
        self.data["volumeSamples"] = json!(samples);
        self.data["mappedSharedBytes"] =
            json!(current.filter(|_| !plan.volume_estimates.is_empty()));
        self.data["sampleFinishedUtcMs"] = json!(now_utc_ms());
    }
    pub fn finish(mut self, res: &Result<DedupPlan>) -> Value {
        let end = usage();
        let io = self.start.io.zip(end.io);
        self.data["resources"] = json!({"cpu100ns":delta(self.start.cpu,end.cpu),
            "processPeakWorkingSetBytes":end.peak,
            "readBytes":io.map(|(a,b)|b.ReadTransferCount.saturating_sub(a.ReadTransferCount)),
            "writtenBytes":io.map(|(a,b)|b.WriteTransferCount.saturating_sub(a.WriteTransferCount))});
        match res {
            Ok(plan) => {
                let s = &plan.summary;
                let e = plan.execution.as_ref();
                self.data["summary"] = json!(s);
                self.data["timings"] = json!(plan.timings);
                self.data["fingerprintCandidates"] = json!(s.considered_files);
                self.data["fullHashCandidates"] = json!(self.full_candidates);
                self.data["estimatedReclaimableBytes"] = json!(s.estimated_reclaimable_bytes);
                self.data["hashReadBytes"] = json!(s.hash_read_bytes);
                #[cfg(feature = "experimental-hybrid")]
                if let Some(h) = &plan.hybrid {
                    self.data["matchedBlocks"] = json!(h.matched_blocks);
                    self.data["blockHashReadBytes"] = json!(h.hash_read_bytes);
                    self.data["hashReadBytes"] = json!(s.hash_read_bytes + h.hash_read_bytes);
                    self.data["estimatedReclaimableBytes"] = json!(h.total_bytes);
                    self.data["hybridMs"] = json!(h.elapsed_ms);
                    self.data["extentLimitSkips"] = json!(h.extent_limit_skips);
                }
                let mut reasons = BTreeMap::new();
                for skip in plan
                    .skipped
                    .iter()
                    .chain(e.into_iter().flat_map(|e| &e.skipped))
                {
                    *reasons.entry(&skip.reason).or_insert(0u64) += 1;
                }
                self.data["skipReasons"] = json!(reasons);
                self.data["executionMs"] = json!(e.map(|e| e.elapsed_ms));
                self.data["verificationReadBytes"] = json!(e.map(|e| e.verification_read_bytes));
                self.data["newlySharedBytes"] = json!(e.map(|e| e.newly_shared_bytes));
                self.data["unverifiedBytes"] =
                    json!(e.map(|e| e.cloned_bytes.saturating_sub(e.newly_shared_bytes)));
            }
            Err(err) => {
                if let Some(data) = &err.data {
                    let e = &data["execution"];
                    self.data["newlySharedBytes"] = e["newlySharedBytes"].clone();
                    self.data["verificationReadBytes"] = e["verificationReadBytes"].clone();
                    self.data["unverifiedBytes"] = json!(
                        e["clonedBytes"]
                            .as_u64()
                            .zip(e["newlySharedBytes"].as_u64())
                            .map(|(a, b)| a.saturating_sub(b))
                    );
                }
            }
        }
        self.data
    }
}
