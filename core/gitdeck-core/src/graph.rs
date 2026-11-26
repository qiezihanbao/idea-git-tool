//! 提交图布局：把按顺序排列的提交分配到泳道（lane），并生成每行需要绘制的线段。
//!
//! 每行分上下两半绘制：
//! - `Top`：从行顶部的泳道 `from_lane` 连到本行节点（`to_lane` 即节点所在泳道）；
//! - `Bottom`：从本行节点连到行底部的泳道 `to_lane`（指向父提交）；
//! - `Full`：穿过本行的泳道，从顶部 `from_lane` 连到底部 `to_lane`。
//!
//! 每行结束后会压缩空出的泳道，因此 `from_lane` 与 `to_lane` 可能不同，绘制为斜线。
//!
//! 支持通过 [`GraphLayouter`] 跨页增量计算，无需在加载更多提交时重算整张图。

use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum EdgePart {
    Full,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct GraphEdge {
    pub from_lane: u32,
    pub to_lane: u32,
    pub part: EdgePart,
    /// 颜色序号，由 UI 映射到调色板。
    pub color: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct GraphRow {
    /// 节点所在泳道。
    pub lane: u32,
    pub color: u32,
    pub edges: Vec<GraphEdge>,
    /// 本行用到的泳道数，用于计算图形列宽。
    pub width: u32,
}

#[derive(Debug, Clone, Copy)]
struct Lane {
    /// 该泳道等待的下一个提交（驻留后的内部 ID）。
    target: u32,
    color: u32,
}

/// 有状态的提交图布局器：把哈希驻留为 `u32` ID 并复用临时缓冲区，
/// 单行复杂度由 O(lanes²) 降为 O(lanes)，同时支持跨分页流式追加。
#[derive(Debug, Default)]
pub struct GraphLayouter {
    intern: HashMap<String, u32>,
    next_id: u32,
    lanes: Vec<Lane>,
    next_color: u32,
    // 复用的临时缓冲区，避免每行重复分配堆内存。
    incoming: Vec<usize>,
    is_incoming: Vec<bool>,
    next_lanes: Vec<Option<Lane>>,
    parent_slots: Vec<(usize, u32)>,
    compacted: Vec<usize>,
}

impl GraphLayouter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(commits_hint: usize) -> Self {
        Self {
            intern: HashMap::with_capacity(commits_hint),
            ..Self::default()
        }
    }

    #[inline]
    fn intern_hash(&mut self, hash: &str) -> u32 {
        if let Some(&id) = self.intern.get(hash) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.intern.insert(hash.to_owned(), id);
        id
    }

    #[inline]
    fn alloc_color(&mut self) -> u32 {
        let c = self.next_color;
        self.next_color += 1;
        c
    }

    /// 推入下一条提交（子提交在父提交之前），返回该行的图形布局。
    pub fn push(&mut self, hash: &str, parents: &[String]) -> GraphRow {
        let hash_id = self.intern_hash(hash);

        let lane_count = self.lanes.len();
        self.incoming.clear();
        self.is_incoming.clear();
        self.is_incoming.resize(lane_count, false);

        for (i, lane) in self.lanes.iter().enumerate() {
            if lane.target == hash_id {
                self.incoming.push(i);
                self.is_incoming[i] = true;
            }
        }

        // 没有泳道在等待它：这是一个分支的顶端，放在最右侧的新泳道。
        let (node_lane, color) = match self.incoming.first() {
            Some(&i) => (i, self.lanes[i].color),
            None => (lane_count, self.alloc_color()),
        };

        let mut edges = Vec::with_capacity(lane_count + parents.len() + 1);
        for &i in &self.incoming {
            edges.push(GraphEdge {
                from_lane: i as u32,
                to_lane: node_lane as u32,
                part: EdgePart::Top,
                color: self.lanes[i].color,
            });
        }

        self.next_lanes.clear();
        self.next_lanes.reserve(lane_count + parents.len() + 1);
        for (i, &lane) in self.lanes.iter().enumerate() {
            self.next_lanes.push((!self.is_incoming[i]).then_some(lane));
        }
        if node_lane == self.next_lanes.len() {
            self.next_lanes.push(None);
        }

        // 每个父提交落到的泳道（压缩前的下标）与连线颜色。
        self.parent_slots.clear();
        for (index, parent) in parents.iter().enumerate() {
            let parent_id = self.intern_hash(parent);
            if let Some(j) = self
                .next_lanes
                .iter()
                .position(|l| l.is_some_and(|l| l.target == parent_id))
            {
                // 父提交已被其他泳道等待：本分支汇入该泳道。
                self.parent_slots.push((j, color));
            } else if index == 0 && self.next_lanes[node_lane].is_none() {
                // 第一个父提交沿用当前泳道和颜色。
                self.next_lanes[node_lane] = Some(Lane {
                    target: parent_id,
                    color,
                });
                self.parent_slots.push((node_lane, color));
            } else {
                // 其他父提交（合并进来的分支）开新泳道：优先使用节点右侧的空位。
                let c = self.alloc_color();
                let slot = (node_lane + 1..self.next_lanes.len())
                    .find(|&k| self.next_lanes[k].is_none())
                    .unwrap_or_else(|| {
                        self.next_lanes.push(None);
                        self.next_lanes.len() - 1
                    });
                self.next_lanes[slot] = Some(Lane {
                    target: parent_id,
                    color: c,
                });
                self.parent_slots.push((slot, c));
            }
        }

        // 压缩空泳道：旧下标 → 新下标。
        self.compacted.clear();
        self.compacted.resize(self.next_lanes.len(), 0);
        let mut k = 0;
        for (i, lane) in self.next_lanes.iter().enumerate() {
            self.compacted[i] = k;
            if lane.is_some() {
                k += 1;
            }
        }

        for (i, lane) in self.lanes.iter().enumerate() {
            if !self.is_incoming[i] {
                edges.push(GraphEdge {
                    from_lane: i as u32,
                    to_lane: self.compacted[i] as u32,
                    part: EdgePart::Full,
                    color: lane.color,
                });
            }
        }
        for &(slot, c) in &self.parent_slots {
            edges.push(GraphEdge {
                from_lane: node_lane as u32,
                to_lane: self.compacted[slot] as u32,
                part: EdgePart::Bottom,
                color: c,
            });
        }

        let before = self.lanes.len();
        self.lanes.clear();
        self.lanes.extend(self.next_lanes.iter().flatten().copied());
        GraphRow {
            lane: node_lane as u32,
            color,
            edges,
            width: before.max(self.lanes.len()).max(node_lane + 1) as u32,
        }
    }
}

/// `commits` 按显示顺序排列（子提交在父提交之前），每项为 `(哈希, 父提交)`。
pub fn layout<P>(commits: &[(String, P)]) -> Vec<GraphRow>
where
    P: AsRef<[String]>,
{
    let mut layouter = GraphLayouter::with_capacity(commits.len());
    commits
        .iter()
        .map(|(hash, parents)| layouter.push(hash, parents.as_ref()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commits(spec: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
        spec.iter()
            .map(|(h, ps)| (h.to_string(), ps.iter().map(|p| p.to_string()).collect()))
            .collect()
    }

    fn edge(from: u32, to: u32, part: EdgePart, color: u32) -> GraphEdge {
        GraphEdge {
            from_lane: from,
            to_lane: to,
            part,
            color,
        }
    }

    #[test]
    fn linear_history_stays_in_one_lane() {
        let rows = layout(&commits(&[("c", &["b"]), ("b", &["a"]), ("a", &[])]));
        assert!(
            rows.iter()
                .all(|r| r.lane == 0 && r.color == 0 && r.width == 1)
        );
        assert_eq!(rows[0].edges, [edge(0, 0, EdgePart::Bottom, 0)]);
        assert_eq!(
            rows[1].edges,
            [
                edge(0, 0, EdgePart::Top, 0),
                edge(0, 0, EdgePart::Bottom, 0)
            ]
        );
        assert_eq!(rows[2].edges, [edge(0, 0, EdgePart::Top, 0)]);
    }

    #[test]
    fn branch_and_merge() {
        // m 合并 b，a 与 b 都基于 base。
        let rows = layout(&commits(&[
            ("m", &["a", "b"]),
            ("b", &["base"]),
            ("a", &["base"]),
            ("base", &[]),
        ]));

        // m：第一个父提交留在泳道 0，第二个父提交开新泳道 1。
        assert_eq!((rows[0].lane, rows[0].width), (0, 2));
        assert_eq!(
            rows[0].edges,
            [
                edge(0, 0, EdgePart::Bottom, 0),
                edge(0, 1, EdgePart::Bottom, 1)
            ]
        );
        // b 在泳道 1，泳道 0 穿过。
        assert_eq!((rows[1].lane, rows[1].color), (1, 1));
        assert!(rows[1].edges.contains(&edge(0, 0, EdgePart::Full, 0)));
        assert!(rows[1].edges.contains(&edge(1, 1, EdgePart::Bottom, 1)));
        // a 汇入等待 base 的泳道 1；压缩后该泳道移到 0，穿过线画成斜线。
        assert_eq!(rows[2].lane, 0);
        assert!(rows[2].edges.contains(&edge(1, 0, EdgePart::Full, 1)));
        assert!(rows[2].edges.contains(&edge(0, 0, EdgePart::Bottom, 0)));
        // base 只有一条入线。
        assert_eq!(rows[3].lane, 0);
        assert_eq!(rows[3].edges, [edge(0, 0, EdgePart::Top, 1)]);
    }

    #[test]
    fn two_branch_heads_share_history() {
        // 两个分支顶端 x、y 都指向 base。
        let rows = layout(&commits(&[
            ("x", &["base"]),
            ("y", &["base"]),
            ("base", &[]),
        ]));
        assert_eq!(rows[0].lane, 0);
        assert_eq!((rows[1].lane, rows[1].color), (1, 1));
        // y 的父提交已在泳道 0 等待：y 汇入泳道 0。
        assert!(rows[1].edges.contains(&edge(1, 0, EdgePart::Bottom, 1)));
        assert_eq!(rows[2].edges, [edge(0, 0, EdgePart::Top, 0)]);
    }

    #[test]
    fn parent_outside_list_keeps_lane_open() {
        // 分页或筛选后父提交不在列表中：线条延伸到底部。
        let rows = layout(&commits(&[("b", &["a"])]));
        assert_eq!(rows[0].edges, [edge(0, 0, EdgePart::Bottom, 0)]);
    }

    #[test]
    fn incremental_layouter_matches_batch_layout() {
        let input = commits(&[
            ("m", &["a", "b"]),
            ("b", &["base"]),
            ("a", &["base"]),
            ("base", &[]),
        ]);
        let batch = layout(&input);
        let mut inc = GraphLayouter::new();
        let streamed: Vec<GraphRow> = input.iter().map(|(h, ps)| inc.push(h, ps)).collect();
        assert_eq!(batch, streamed);
    }
}
