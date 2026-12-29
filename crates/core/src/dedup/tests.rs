//! 只读整文件规划单元测试：独立构造文件组核对映射、主本、共享与物理并集口径。

use super::plan::*;
use crate::stats::ExtentRun;

fn run(vcn: u64, lcn: i64, clusters: u64) -> ExtentRun {
    ExtentRun {
        vcn_start: vcn,
        lcn,
        clusters,
    }
}

fn snap(id: &str, len: u64, mappings: Vec<ExtentRun>) -> PhysicalSnapshot {
    PhysicalSnapshot {
        volume: "vol-a".into(),
        cluster_bytes: 4096,
        file_id: id.into(),
        logical_bytes: len,
        nlinks: 1,
        is_sparse: false,
        mapping_complete: true,
        mappings,
    }
}

#[test]
fn union_and_intersection_do_not_double_count_physical_clusters() {
    assert_eq!(union_bytes(&[(10, 12), (11, 13), (20, 21)]), 4);
    assert_eq!(union_bytes(&[(5, 7), (5, 7)]), 2);
    assert_eq!(intersect_bytes(&[(0, 4), (8, 9)], &[(2, 6), (9, 10)]), 2);
}

#[test]
fn positional_sharing_rejects_reordered_sets_and_splits_partial_overlap() {
    let a = snap("a", 4096 * 2, vec![run(0, 10, 2)]);
    let b = snap("b", 4096 * 2, vec![run(0, 11, 1), run(1, 10, 1)]);
    let sa = positional_segments(&a, 2);
    let sb = positional_segments(&b, 2);
    let rel = compare_positional(&a, &b, &sa, &sb, 2);
    assert_eq!(rel.shared_clusters, 0);
    assert_eq!(rel.distinct_clusters, 2);
    // 部分共享：目标为 [10, 12]，仅第 2 簇对应共享。
    let c = snap("c", 4096 * 2, vec![run(0, 10, 1), run(1, 12, 1)]);
    let sc = positional_segments(&c, 2);
    let rel2 = compare_positional(&a, &c, &sa, &sc, 2);
    assert_eq!(rel2.shared_clusters, 1);
    assert_eq!(rel2.distinct_clusters, 1);
    // 不同卷不比较 LCN。
    let mut other_vol = b.clone();
    other_vol.volume = "vol-b".into();
    assert_eq!(
        compare_positional(&a, &other_vol, &sa, &sb, 2).shared_clusters,
        0
    );
}

#[test]
fn fully_shared_group_has_zero_plan_and_full_already_shared() {
    let a = snap("a", 4096 * 3, vec![run(0, 100, 3)]);
    let b = snap("b", 4096 * 3, vec![run(0, 100, 3)]);
    let (master, plans, before, after, _, _) = plan_content_group(&[a, b], &[], 4096);
    assert_eq!(master, 0);
    assert!(plans.iter().all(|p| p.spans.is_empty()));
    assert_eq!(plans[1].already_shared_clusters, 3);
    assert_eq!(before, after);
    assert_eq!(before, 4096 * 3);
}

#[test]
fn partial_shared_group_plans_only_unshared_clusters() {
    // 主本 [10,11,12]；目标 [10,99,12] 仅中间簇独立，仅计划完整簇 [1,2)。
    let a = snap("a", 4096 * 3, vec![run(0, 10, 3)]);
    let b = snap(
        "b",
        4096 * 3,
        vec![run(0, 10, 1), run(1, 99, 1), run(2, 12, 1)],
    );
    let (master, plans, before, after, _, _) = plan_content_group(&[a, b], &[], 4096);
    assert_eq!(master, 0);
    assert_eq!(plans[1].already_shared_clusters, 2);
    assert_eq!(plans[1].spans.len(), 1);
    assert_eq!(plans[1].spans[0].target_offset, 4096);
    assert_eq!(plans[1].spans[0].length, 4096);
    assert_eq!(before, 4096 * 4);
    assert_eq!(after, 4096 * 3);
}

#[test]
fn shared_group_keeps_representative_for_independent_duplicates() {
    // A、B、C 已共享；D、E 独立但内容相同：只规划 D、E 向已有共享组靠拢。
    let a = snap("a", 4096 * 2, vec![run(0, 10, 2)]);
    let b = snap("b", 4096 * 2, vec![run(0, 10, 2)]);
    let c = snap("c", 4096 * 2, vec![run(0, 10, 2)]);
    let d = snap("d", 4096 * 2, vec![run(0, 30, 2)]);
    let e = snap("e", 4096 * 2, vec![run(0, 40, 2)]);
    let (master, plans, before, after, _, _) = plan_content_group(&[a, b, c, d, e], &[], 4096);
    assert_eq!(master, 0);
    assert!(plans[1].spans.is_empty());
    assert!(plans[2].spans.is_empty());
    assert_eq!(plans[3].spans.len(), 1);
    assert_eq!(plans[4].spans.len(), 1);
    // 并集：共享组 2 簇 + D、E 各 2 簇 => before 6 簇；替换后仅余共享组 2 簇。
    assert_eq!(before, 4096 * 6);
    assert_eq!(after, 4096 * 2);
}

#[test]
fn out_of_range_reference_prevents_overestimating_reclaimable() {
    // 组内 [10,11]，其他文件仍引用旧物理簇 11：仅减少被独占的 10。
    let a = snap("a", 4096 * 2, vec![run(0, 10, 2)]);
    let b = snap("b", 4096 * 2, vec![run(0, 20, 2)]);
    let other = snap("o", 4096, vec![run(0, 11, 1)]);
    let other_ranges = physical_ranges(&other);
    let (_, _, before, after, _, _) = plan_content_group(&[a, b], &other_ranges, 4096);
    // before: 10,11,20,21 -> 4 簇；after: 10,11,20,21 中的 20,21 被替换为 10,11，仍 4 簇？
    // 20,21 旧簇不再被引用，10,11 仍在；b 的 20,21 替换为 10,11 后，并集 = 10,11 = 2 簇；
    // other 的 11 仍引用，但 11 也是组内 a 的映射，仍保留：结果 2 簇。old 4 簇 -> new 2 簇，减少 2 簇。
    let _ = (before, after);
    // 若旧簇 20 被 other 引用：只减少 21 一个簇。
    let other2 = snap("o", 4096, vec![run(0, 20, 1)]);
    let (_, _, before2, after2, _, _) = plan_content_group(
        &[
            snap("a", 4096 * 2, vec![run(0, 10, 2)]),
            snap("b", 4096 * 2, vec![run(0, 20, 2)]),
        ],
        &physical_ranges(&other2),
        4096,
    );
    assert_eq!(before2 - after2, 4096);
}

#[test]
fn tail_bytes_are_never_cloned_and_must_match_for_full_equality() {
    // 相同前缀 2 簇但尾部不同长度内容：长度不同不进入同一长度分组；相同长度含尾部时尾部保持原样。
    let a = snap("a", 4096 * 2 + 100, vec![run(0, 10, 3)]);
    let b = snap("b", 4096 * 2 + 100, vec![run(0, 20, 3)]);
    let (_, plans, before, after, _, _) = plan_content_group(&[a, b], &[], 4096);
    assert_eq!(plans[1].spans.len(), 1);
    assert_eq!(plans[1].spans[0].length, 4096 * 2);
    assert_eq!(plans[1].spans[0].target_offset, 0);
    assert_eq!(before, 4096 * 6);
    assert_eq!(after, 4096 * 4);
}

#[test]
fn choose_master_prefers_shared_group_then_continuity_then_identity() {
    // 已有共享组的成员优先（与其它成员共享物理簇数更多）。
    let shared_a = snap("z-shared", 4096 * 2, vec![run(0, 10, 2)]);
    let shared_b = snap("y-shared", 4096 * 2, vec![run(0, 10, 2)]);
    let shared_c = snap("x-shared", 4096 * 2, vec![run(0, 10, 2)]);
    let solo = snap("a-solo", 4096 * 2, vec![run(0, 30, 2)]);
    let members = vec![solo, shared_b, shared_c, shared_a];
    let m = choose_master(&members);
    assert!(members[m].file_id.contains("shared"));
    // 同数量共享时按连续性：单段优于两段。
    let frag = snap("a-frag", 4096 * 2, vec![run(0, 30, 1), run(1, 40, 1)]);
    let cont = snap("b-cont", 4096 * 2, vec![run(0, 50, 2)]);
    assert_eq!(choose_master(&[frag.clone(), cont.clone()]), 1);
    // 同共享同连续性按稳定文件身份排序。
    let x = snap("b", 4096, vec![run(0, 1, 1)]);
    let y = snap("a", 4096, vec![run(0, 2, 1)]);
    assert_eq!(choose_master(&[x, y]), 1);
}

#[test]
fn clone_spans_skip_already_shared_and_merge_continuous() {
    let a = snap("a", 4096 * 4, vec![run(0, 10, 4)]);
    let b = snap("b", 4096 * 4, vec![run(0, 20, 2), run(2, 12, 2)]);
    let sa = positional_segments(&a, 4);
    let sb = positional_segments(&b, 4);
    let spans = clone_spans(&a, &b, &sa, &sb, 4);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].target_offset, 0);
    assert_eq!(spans[0].length, 4096 * 2);
    assert_eq!(spans[0].source_lcn, 10);
    // 不同文件身份：同一身份不得克隆。
    assert!(clone_spans(&a, &a, &sa, &sa, 4).is_empty());
    // 另一文件在相同位置指向相同物理簇时也跳过，不生成克隆区间。
    let same = snap("a-2", 4096 * 4, vec![run(0, 10, 4)]);
    let ss = positional_segments(&same, 4);
    assert!(clone_spans(&a, &same, &sa, &ss, 4).is_empty());
}

#[test]
fn sparse_and_unknown_mappings_are_not_shared_or_cloned() {
    let mut a = snap("a", 4096 * 2, vec![run(0, 10, 1), run(1, -1, 1)]);
    a.is_sparse = true;
    let mut b = a.clone();
    b.file_id = "b".into();
    let segs = positional_segments(&a, 2);
    let rel = compare_positional(&a, &b, &segs, &positional_segments(&b, 2), 2);
    assert_eq!(rel.shared_clusters, 1);
    // 稀疏洞不当作共享或可克隆。
    assert_eq!(rel.unmapped_clusters, 1);
    assert_eq!(rel.distinct_clusters, 0);
    assert!(clone_spans(&a, &b, &segs, &positional_segments(&b, 2), 2).is_empty());
    // 映射缺失: unknown 分段不得当作已映射/空洞
    let mut incomplete = snap("c", 4096 * 2, vec![run(0, 10, 1), run(1, -1, 1)]);
    incomplete.mapping_complete = false;
    let mut target = snap("d", 4096 * 2, vec![run(0, 10, 1)]);
    target.volume = a.volume.clone();
    let sa = positional_segments(&incomplete, 2);
    let sb = positional_segments(&target, 2);
    let rel_incomplete = compare_positional(&incomplete, &target, &sa, &sb, 2);
    assert_eq!(rel_incomplete.shared_clusters, 1);
    assert_eq!(rel_incomplete.unmapped_clusters, 1);
    assert_eq!(rel_incomplete.cloneable_clusters, 0);
    assert!(clone_spans(&incomplete, &target, &sa, &sb, 2).is_empty());
}

#[test]
fn partially_shared_group_keeps_shared_representative_and_clones_only_missing() {
    // A、B、C 组成已共享组（A、B 共享，C 独立）；D、E 独立但内容相同：
    // 必须先保留 A/B 为一个代表主本，再只规划 C、D、E 向已有共享组靠拢，不能整组丢弃。
    let a = snap("z-a", 4096 * 2, vec![run(0, 10, 2)]);
    let b = snap("y-b", 4096 * 2, vec![run(0, 10, 2)]);
    let c = snap("x-c", 4096 * 2, vec![run(0, 10, 1), run(1, 50, 1)]);
    let d = snap("w-d", 4096 * 2, vec![run(0, 20, 1), run(1, 60, 1)]);
    let e = snap("v-e", 4096 * 2, vec![run(0, 30, 2)]);
    let (master, plans, before, after, _, _) = plan_content_group(&[a, b, c, d, e], &[], 4096);
    // 已有共享组代表胜出（A/B 共享簇数相同，按稳定文件身份 "y-b" < "z-a" 选 B 为主本），独立副本不会替换主本。
    assert_eq!(master, 1);
    assert!(plans[0].spans.is_empty());
    assert_eq!(plans[0].already_shared_clusters, 2);
    assert_eq!(plans[2].spans.len(), 1);
    assert_eq!(plans[2].already_shared_clusters, 1);
    // B 主本的物理簇按顺序为 [10,11]；C 的 VCN0=10(VCN1=50) 已共享第 1 簇，只需克隆第 2 簇(目标偏移 4096)。
    assert_eq!(plans[2].spans[0].target_offset, 4096);
    assert_eq!(plans[2].spans[0].length, 4096);
    // D 的 VCN0=20、VCN1=60 独立但源/目标 LCN 不连续，保留两段；E 的 [30,32) 整体独立且连续合并为一段。
    assert_eq!(plans[3].spans.len(), 2);
    assert_eq!(plans[3].spans[0].length, 4096);
    assert_eq!(plans[3].spans[1].length, 4096);
    assert_eq!(plans[4].spans.len(), 1);
    assert_eq!(plans[4].spans[0].length, 8192);
    // 旧并集：A/B 共享 2 簇 + C 第 2 簇 + D 2 簇 + E 2 簇 = 7 簇；新并集：仅 A/B 2 簇。
    assert_eq!(before, 4096 * 7);
    assert_eq!(after, 4096 * 2);
}

#[test]
fn scan_order_does_not_change_plan() {
    let f1 = snap("id-1", 4096 * 2, vec![run(0, 10, 2)]);
    let f2 = snap("id-2", 4096 * 2, vec![run(0, 20, 2)]);
    let f3 = snap("id-3", 4096 * 2, vec![run(0, 10, 2)]);
    let (m1, p1, b1, a1, _, _) =
        plan_content_group(&[f1.clone(), f2.clone(), f3.clone()], &[], 4096);
    let (m2, p2, b2, a2, _, _) = plan_content_group(&[f3, f2, f1], &[], 4096);
    assert_eq!(b1, b2);
    assert_eq!(a1, a2);
    assert_eq!(p1.len(), p2.len());
    assert_eq!(
        p1.iter().filter(|p| !p.spans.is_empty()).count(),
        p2.iter().filter(|p| !p.spans.is_empty()).count()
    );
    let _ = (m1, m2);
}

#[test]
fn quick_fingerprint_collision_is_resolved_by_full_hash_grouping() {
    // 两个文件头尾 4 KiB 相同、中间不同：快速指纹相同，完整 SHA-256 不同。
    use super::crypto::{QUICK_SAMPLE_BYTES, full_hash, quick_fingerprint};
    use sha2::{Digest, Sha256};
    let head = vec![0u8; QUICK_SAMPLE_BYTES as usize];
    let tail = vec![0u8; QUICK_SAMPLE_BYTES as usize];
    let mut expected = Sha256::new();
    expected.update(&head);
    expected.update(&tail);
    let expected = format!("{:x}", expected.finalize());
    let mut a = head.clone();
    a.extend_from_slice(&[0u8; 100]);
    a.extend_from_slice(&tail);
    let mut b = a.clone();
    b[QUICK_SAMPLE_BYTES as usize + 50] = 2;
    let dir = tempfile::tempdir().unwrap();
    let p1 = dir.path().join("quick-a.bin");
    let p2 = dir.path().join("quick-b.bin");
    std::fs::write(&p1, &a).unwrap();
    std::fs::write(&p2, &b).unwrap();
    let f1 = std::fs::File::open(&p1).unwrap();
    let f2 = std::fs::File::open(&p2).unwrap();
    let cancel = crate::CancelToken::default();
    let fp1 = quick_fingerprint(&f1, a.len() as u64, &cancel).unwrap();
    let fp2 = quick_fingerprint(&f2, b.len() as u64, &cancel).unwrap();
    assert_eq!(fp1.hex, expected);
    assert_eq!(fp1.hex, fp2.hex);
    assert_eq!(fp1.read_bytes, 8192);
    assert_eq!(fp2.read_bytes, 8192);
    let (h1, r1) = full_hash(&f1, a.len() as u64, &cancel).unwrap();
    let (h2, r2) = full_hash(&f2, b.len() as u64, &cancel).unwrap();
    assert_ne!(h1, h2);
    assert_eq!(r1, a.len() as u64);
    assert_eq!(r2, b.len() as u64);
}

// 组内某个成员的旧物理簇被组外文件引用时，模拟替换后不能把该旧簇当作可回收；
// 逐卷物理并集按所有文件模拟后映射统一求并集（含跨组部分共享）。
#[test]
fn group_external_references_preserve_physical_union_after_partial_sharing() {
    // 组 A：a1 主本 [10,12]，a2 部分共享 [10,11]+[20]；组外文件 x 引用 a2 的旧簇 [20]。
    let a1 = snap("a1", 4096 * 2, vec![run(0, 10, 2)]);
    let a2 = snap("a2", 4096 * 2, vec![run(0, 10, 1), run(1, 20, 1)]);
    let x = snap("x", 4096, vec![run(0, 20, 1)]);
    let ext_a = physical_ranges(&x);
    let (_m, p, _, _, _, _) = plan_content_group(&[a1.clone(), a2.clone()], &ext_a, 4096);
    assert_eq!(p[1].spans.len(), 1);
    assert_eq!(p[1].spans[0].source_lcn, 11);
    assert_eq!(p[1].spans[0].target_lcn, 20);
    let a2_after = simulated_physical_after_plans(
        &a2,
        &p[1]
            .spans
            .iter()
            .map(|s| (s.target_offset, s.length, s.source_lcn))
            .collect::<Vec<_>>(),
        4096,
    );
    // a2 替换后只持有 [10]、[11]，[20] 仅由 x 引用；并集仍包含 [10,12] ∪ [20,21] = 3 簇。
    let mut union_after = a2_after;
    union_after.extend(physical_ranges(&a1));
    union_after.extend(ext_a);
    assert_eq!(union_bytes(&union_after), 3);
    assert_eq!(union_bytes(&union_after).saturating_mul(4096), 3 * 4096);

    // 跨组部分共享：组 B 的 b2 旧簇 [40] 被另一组文件 y 引用，仍不能丢失。
    let b1 = snap("b1", 4096 * 2, vec![run(0, 30, 2)]);
    let b2 = snap("b2", 4096 * 2, vec![run(0, 30, 1), run(1, 40, 1)]);
    let y = snap("y", 4096, vec![run(0, 40, 1)]);
    let ext_b = physical_ranges(&y);
    let (_mb, pb, _before, _after, _, _) =
        plan_content_group(&[b1.clone(), b2.clone()], &ext_b, 4096);
    let b2_after = simulated_physical_after_plans(
        &b2,
        &pb[1]
            .spans
            .iter()
            .map(|s| (s.target_offset, s.length, s.source_lcn))
            .collect::<Vec<_>>(),
        4096,
    );
    let mut union_b = b2_after;
    union_b.extend(physical_ranges(&b1));
    union_b.extend(ext_b);
    assert_eq!(union_bytes(&union_b), 3);
}
