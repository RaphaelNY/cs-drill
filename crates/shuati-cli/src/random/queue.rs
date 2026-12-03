//! 抽题队列：Fisher-Yates 洗牌 + 一轮用完再重洗的发牌器。
//!
//! 纯逻辑，离线可定序单测：随机源是注入的 `FnMut() -> f64`，测试给固定序列。
//! 语义见父模块文档：一轮之内绝不重复，走完一轮才可能撞见同一题。

/// Fisher-Yates 洗牌（由后往前）。`rand` 返回 `[0,1)` 均匀随机数，测试注入定序序列。
///
/// 不修改入参，返回新 `Vec`；长度与元素集合不变（只是顺序变）。
pub fn shuffled<T: Clone>(items: &[T], rand: impl FnMut() -> f64) -> Vec<T> {
    let mut rand = rand;
    shuffle_indices(items.len(), &mut rand)
        .into_iter()
        .map(|i| items[i].clone())
        .collect()
}

/// 洗牌一个下标排列：`order[k]` = 本轮第 k 个取的源下标。
///
/// 收 `&mut dyn FnMut` 而不是泛型：这里只洗一遍下标，动态派发足够，
/// 也免得每种随机源各单态化一份。
fn shuffle_indices(n: usize, rand: &mut dyn FnMut() -> f64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        let j = pick_index(rand(), i + 1);
        order.swap(i, j);
    }
    order
}

/// `rand() * span` → `[0, span)` 的下标。
///
/// 注入的随机源可能返回 1.0、负数或 NaN（测试里为了定序都会出现），
/// 所以这里自己钳：非有限/负数按 0，1.0 按 `span - 1`，绝不越界。
fn pick_index(r: f64, span: usize) -> usize {
    if span <= 1 {
        return 0;
    }
    let scaled = r * span as f64;
    if !scaled.is_finite() || scaled <= 0.0 {
        return 0;
    }
    (scaled as usize).min(span - 1)
}

/// 无限抽题队列：洗好一轮，逐个取；一轮取尽后重洗再来。
///
/// 源数据保持调用方给的顺序（只当抽样源），`order` 才是当前这一轮的发牌顺序，
/// 所以「重洗」不会打乱源数据，题量变化也不影响已经发出的部分。
///
/// 随机源以泛型参数 `F` 存着（不是 `Box<dyn FnMut>`）：测试注入的定序源常借用外部状态，
/// 装箱会被 `'static` 挡住；泛型版零分配，`new` 也就照契约收 `impl FnMut() -> f64`。
pub struct DrawQueue<T, F: FnMut() -> f64> {
    source: Vec<T>,
    order: Vec<usize>,
    /// 本轮已经取到 `order` 的第几个
    pos: usize,
    /// 累计发出多少题（= 本轮出题序号）
    served: usize,
    rand: F,
}

impl<T: Clone, F: FnMut() -> f64> DrawQueue<T, F> {
    pub fn new(items: Vec<T>, rand: F) -> Self {
        let mut rand = rand;
        let order = shuffle_indices(items.len(), &mut rand);
        DrawQueue {
            source: items,
            order,
            pos: 0,
            served: 0,
            rand,
        }
    }

    /// 下一题；池子为空时 `None`。一轮取尽会自动重洗，池子非空就永远有下一题。
    ///
    /// 名字不叫 `next` 会更好？它确实不是 `Iterator`（取尽后重洗，永不终止），
    /// 保持 `next` 是为了流程代码读起来直白；这里显式豁免 clippy 的命名提示。
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<T> {
        if self.source.is_empty() {
            return None;
        }
        if self.pos >= self.order.len() {
            let n = self.source.len();
            let order = shuffle_indices(n, &mut self.rand);
            self.order = order;
            self.pos = 0;
        }
        let idx = *self.order.get(self.pos)?;
        self.pos += 1;
        self.served += 1;
        Some(self.source[idx].clone())
    }

    /// 累计发出题数（含跳过；即当前题的 1 起序号）
    pub fn served(&self) -> usize {
        self.served
    }
}

// ============================================================
// 测试
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// 定序随机源：按给定序列依次返回，用尽后固定返回最后一个（避免掩掉 bug）
    fn seq_rand(values: Vec<f64>) -> impl FnMut() -> f64 {
        let cursor = Cell::new(0usize);
        let last = *values.last().expect("序列非空");
        move || {
            let i = cursor.get();
            cursor.set(i + 1);
            values.get(i).copied().unwrap_or(last)
        }
    }

    // ---------------- 洗牌 ----------------

    #[test]
    fn shuffled_returns_permutation_without_touching_input() {
        let items = vec![1, 2, 3, 4, 5];
        let before = items.clone();
        let out = shuffled(&items, || 0.5);
        assert_eq!(items, before, "不得修改入参");
        assert_eq!(out.len(), items.len());
        let mut sorted = out.clone();
        sorted.sort();
        assert_eq!(sorted, items, "元素集合不变，只是顺序变");
    }

    #[test]
    fn shuffled_follows_injected_random_source() {
        // 恒 0.0：每次都与位置 0 交换 → 左旋一位 [1,2,3,0]
        assert_eq!(shuffled(&[0, 1, 2, 3], || 0.0), vec![1, 2, 3, 0]);
        // 恒 0.999：j 恒等于 i，等于没动
        assert_eq!(shuffled(&[0, 1, 2, 3], || 0.999), vec![0, 1, 2, 3]);
        // 定序序列能唯一定序：[a,b,c] 两次交换 j = 1, 1（i=2 上 j=(0.5*3)=1）
        let seq = vec![0.5, 2.0 / 3.0];
        // i=2: swap(2,1) → [a,c,b]；i=1: j=(0.666*2)=1 自交换 → 顺序不变
        assert_eq!(
            shuffled(&["a", "b", "c"], seq_rand(seq)),
            vec!["a", "c", "b"]
        );
    }

    #[test]
    fn shuffled_handles_empty_and_single() {
        let empty: Vec<u8> = Vec::new();
        assert!(shuffled(&empty, || 0.5).is_empty());
        assert_eq!(shuffled(&["only"], || 0.5), vec!["only"]);
    }

    #[test]
    fn pick_index_never_leaves_range() {
        assert_eq!(pick_index(0.0, 4), 0);
        assert_eq!(pick_index(1.0, 4), 3, "1.0 越界要钳住");
        assert_eq!(pick_index(-0.5, 4), 0, "负数按 0");
        assert_eq!(pick_index(f64::NAN, 4), 0, "NaN 按 0");
        assert_eq!(pick_index(0.5, 1), 0);
    }

    // ---------------- 抽题队列 ----------------

    #[test]
    fn draw_queue_serves_every_item_before_repeating() {
        let mut queue = DrawQueue::new(vec!["a", "b", "c", "d"], || 0.5);
        assert_eq!(queue.served(), 0);
        let first: Vec<&str> = (0..4).map(|_| queue.next().expect("还有题")).collect();
        assert_eq!(queue.served(), 4);
        let mut sorted = first.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["a", "b", "c", "d"], "一轮之内不重复");

        // 一轮走完才重洗：同一随机源下第二轮顺序与第一轮相同
        let second: Vec<&str> = (0..4).map(|_| queue.next().expect("还有题")).collect();
        assert_eq!(first, second);
        assert_eq!(queue.served(), 8);
    }

    #[test]
    fn draw_queue_advances_in_shuffled_order() {
        // 恒 0.0 → 每轮左旋一位：[b,c,d,a]
        let mut queue = DrawQueue::new(vec!["a", "b", "c", "d"], || 0.0);
        let got: Vec<&str> = (0..6).map(|_| queue.next().expect("还有题")).collect();
        assert_eq!(got, vec!["b", "c", "d", "a", "b", "c"]);
        assert_eq!(queue.served(), 6);
    }

    #[test]
    fn draw_queue_on_empty_pool_is_done() {
        let mut queue = DrawQueue::new(Vec::<u8>::new(), || 0.5);
        assert_eq!(queue.next(), None);
        assert_eq!(queue.next(), None);
        assert_eq!(queue.served(), 0, "空池不发牌，也不记数");
    }
}
