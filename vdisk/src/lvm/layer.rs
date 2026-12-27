//! Read-only LVM mirror, raid1, raid0/raid0_meta and thin devices, layered over validated plain slices.
use super::*;

type Parts = Arc<[Segment]>;
pub(super) enum Layer {
    Mirror(Vec<(Parts, u64)>),
    StripedChildren {
        stripe: u64,
        children: Vec<Parts>,
    },
    Thin(Thin),
}
impl Layer {
    pub(super) fn read(&mut self, pvs: &mut [Disk], at: u64, out: &mut [u8]) -> io::Result<()> {
        match self {
            Self::Mirror(copies) => {
                let (primary, other) = copies
                    .split_first()
                    .ok_or_else(|| bad("无有效 LVM 镜像副本"))?;
                read_segments(&primary.0, pvs, primary.1 + at, out)?;
                if !other.is_empty() {
                    // A divergent mirror is ambiguous; do not silently select a winner.
                    let mut verify = vec![0; out.len().min(MIB as usize)];
                    for (parts, base) in other {
                        for (i, chunk) in out.chunks(MIB as usize).enumerate() {
                            read_segments(
                                parts,
                                pvs,
                                *base + at + i as u64 * MIB,
                                &mut verify[..chunk.len()],
                            )?;
                            ensure(&verify[..chunk.len()] == chunk, "LVM 镜像副本内容不一致")?;
                        }
                    }
                }
                Ok(())
            }
            Self::StripedChildren { stripe, children } => {
                let count = children.len() as u64;
                let mut pos = at;
                let mut dst = out;
                while !dst.is_empty() {
                    let stripe_idx = pos / *stripe;
                    let col = (stripe_idx % count) as usize;
                    let row = stripe_idx / count;
                    let rel = pos % *stripe;
                    let take = (dst.len() as u64).min(*stripe - rel) as usize;
                    read_segments(&children[col], pvs, row * *stripe + rel, &mut dst[..take])?;
                    pos += take as u64;
                    dst = &mut dst[take..];
                }
                Ok(())
            }
            Self::Thin(thin) => thin.read(pvs, at, out),
        }
    }
}

pub(super) fn resolve(
    plans: &mut BTreeMap<String, Plan>,
    pvs: &mut [Disk],
    vg: &str,
    lvs: &Map,
    extent: u64,
) -> io::Result<()> {
    for (name, val) in lvs {
        let Val::Map(def) = val else { continue };
        let full = format!("{vg}/{name}");
        let dest = plans.get(&full).ok_or_else(|| bad("未知 LVM 逻辑卷"))?;
        if !dest.visible || def.num("segment_count")? != 1 {
            continue;
        }
        let Ok(seg) = def.sub("segment1") else {
            continue;
        };
        if seg.num("start_extent")? != 0 {
            continue;
        }
        let plain = |key: &str| -> io::Result<&Plan> {
            let plan = plans
                .get(&format!("{vg}/{key}"))
                .ok_or_else(|| bad("LVM 引用卷缺失"))?;
            if !plan.view.available || plan.layer.is_some() {
                return Err(bad("LVM 引用卷不可用或嵌套过深"));
            }
            Ok(plan)
        };
        let seg_type = seg.text("type").unwrap_or("");
        if !matches!(
            seg_type,
            "thin" | "thin-pool" | "mirror" | "raid1" | "raid0" | "raid0_meta"
        ) {
            continue;
        }
        let result: io::Result<(Layer, String)> = (|| match seg_type {
            "mirror" => {
                let Some(Val::List(items)) = seg.get("mirrors") else {
                    return Err(bad("缺少镜像映射"));
                };
                let count = seg.num("mirror_count")?;
                ensure(
                    (2..=64).contains(&count) && items.len() as u64 == 2 * count,
                    "LVM 镜像数量错误",
                )?;
                let mut copies = Vec::new();
                for pair in items.chunks_exact(2) {
                    let Ok(src) = plain(&pair[0]) else { continue };
                    let start = times(number(&pair[1])?, extent)?;
                    range(start, dest.view.len, src.view.len)?;
                    copies.push((src.segments.clone(), start));
                }
                ensure(!copies.is_empty(), "所有 LVM 镜像副本均缺失")?;
                let note = format!("镜像卷 · 可读副本 {}/{count}", copies.len());
                Ok((Layer::Mirror(copies), note))
            }
            "raid1" => {
                let Some(Val::List(items)) = seg.get("raids") else {
                    return Err(bad("LVM RAID1 缺少子卷映射列表"));
                };
                let count = seg.num("device_count")?;
                ensure(
                    (2..=64).contains(&count) && items.len() as u64 == 2 * count,
                    "LVM RAID1 子卷数量错误",
                )?;
                let mut copies = Vec::new();
                for pair in items.chunks_exact(2) {
                    // pair[0] is rmeta sub-LV, pair[1] is rimage data sub-LV.
                    let Ok(src) = plain(&pair[1]) else { continue };
                    range(0, dest.view.len, src.view.len)?;
                    copies.push((src.segments.clone(), 0));
                }
                ensure(!copies.is_empty(), "所有 LVM RAID1 数据子卷均缺失")?;
                let note = format!("LVM RAID1 · 可读副本 {}/{count}", copies.len());
                Ok((Layer::Mirror(copies), note))
            }
            "raid0" | "raid0_meta" => {
                let Some(Val::List(items)) = seg.get("raids") else {
                    return Err(bad("LVM RAID0 缺少子卷映射列表"));
                };
                let count = seg.num("device_count")?;
                let stripe = times(seg.num("stripe_size")?, 512)?;
                ensure(
                    (2..=64).contains(&count)
                        && stripe >= 4096
                        && stripe.is_power_of_two()
                        && dest.view.len % times(stripe, count)? == 0,
                    "LVM RAID0 条带参数无效",
                )?;
                let per_child = dest.view.len / count;
                let mut children = Vec::with_capacity(count as usize);
                if items.len() as u64 == 2 * count {
                    for pair in items.chunks_exact(2) {
                        let src = plain(&pair[1])?;
                        range(0, per_child, src.view.len)?;
                        children.push(src.segments.clone());
                    }
                } else if items.len() as u64 == count {
                    for name in items {
                        let src = plain(name)?;
                        range(0, per_child, src.view.len)?;
                        children.push(src.segments.clone());
                    }
                } else {
                    return Err(bad("LVM RAID0 子卷列表长度与设备数不匹配"));
                }
                let note = format!(
                    "LVM {} · {count} 路条带 · {} KiB/条带",
                    seg_type.to_ascii_uppercase(),
                    stripe / KIB
                );
                Ok((Layer::StripedChildren { stripe, children }, note))
            }
            "thin" => {
                if seg.contains_key("external_origin") {
                    return Err(unsupported("精简卷关联外部源"));
                }
                let pool = lvs.sub(seg.text("thin_pool")?)?;
                let spec = pool.sub("segment1")?;
                ensure(
                    pool.num("segment_count")? == 1 && spec.text("type")? == "thin-pool",
                    "精简池元数据无效",
                )?;
                let id = seg.num("device_id")?;
                let meta = plain(spec.text("metadata")?)?;
                let data = plain(spec.text("pool")?)?;
                let thin = Thin::open(pvs, meta, data, spec, id)?;
                Ok((Layer::Thin(thin), format!("精简卷 · 设备 {id}")))
            }
            "thin-pool" => Err(unsupported("精简池是映射容器，请选择池内的逻辑卷")),
            _ => Err(unsupported("非分层卷")),
        })();
        let plan = plans.get_mut(&full).unwrap();
        match result {
            Ok((layer, note)) => {
                plan.view.available = true;
                plan.layer = Some(layer);
                plan.view.detail = note;
            }
            Err(e) => {
                plan.view.available = false;
                plan.view.detail = e.to_string();
            }
        }
    }
    Ok(())
}

const PAGE: u64 = 4096;
struct Node {
    at: u64,
    leaf: bool,
    items: Vec<(u64, u64)>,
}
pub(super) struct Thin {
    meta: Parts,
    blocks: u64,
    data: Parts,
    len: u64,
    unit: u64,
    root: u64,
    recent: Vec<Node>,
}
impl Thin {
    fn open(pvs: &mut [Disk], meta: &Plan, data: &Plan, pool: &Map, id: u64) -> io::Result<Self> {
        let mut h = [0; 4096];
        read_segments(&meta.segments, pvs, 0, &mut h)?;
        ensure(
            le32(&h, 0) == (!crc32c(&h[4..]) ^ 160774)
                && le64(&h, 8) == 0
                && le64(&h, 32) == 27022010
                && le32(&h, 40) == 2
                && le32(&h, 340) == 8,
            "dm-thin 超级块校验失败或布局未知",
        )?;
        ensure(
            le32(&h, 4) == 0 && le32(&h, 360) == 0,
            "dm-thin 需要修复或使用了未知特性",
        )?;
        ensure(
            le64(&h, 48) == pool.num("transaction_id")?,
            "dm-thin 事务号与 LVM 元数据不符",
        )?;
        let unit = u64::from(le32(&h, 336)) * 512;
        let blocks = le64(&h, 344);
        ensure(
            (64 * KIB..=GIB).contains(&unit)
                && unit / 512 == pool.num("chunk_size")?
                && blocks > 0
                && blocks <= meta.view.len / PAGE,
            "dm-thin 块大小或元数据长度错误",
        )?;
        let mut mapper = Thin {
            meta: meta.segments.clone(),
            blocks,
            data: data.segments.clone(),
            len: data.view.len,
            unit,
            root: 0,
            recent: Vec::new(),
        };
        mapper.root = mapper
            .lookup(pvs, le64(&h, 320), id)?
            .ok_or_else(|| bad("精简池缺少对应设备"))?;
        ensure(mapper.root > 0 && mapper.root < blocks, "精简卷根节点越界")?;
        Ok(mapper)
    }
    fn node(&mut self, pvs: &mut [Disk], at: u64) -> io::Result<&Node> {
        if let Some(index) = self.recent.iter().position(|n| n.at == at) {
            self.recent[..=index].rotate_right(1);
            return Ok(&self.recent[0]);
        }
        ensure(at != 0 && at < self.blocks, "dm-thin 节点越界")?;
        let mut buf = [0; 4096];
        read_segments(&self.meta, pvs, at * PAGE, &mut buf)?;
        let flags = le32(&buf, 4);
        ensure(
            le32(&buf, 0) == (!crc32c(&buf[4..]) ^ 121107)
                && le64(&buf, 8) == at
                && matches!(flags, 1 | 2),
            "dm-thin 节点签名或位置校验失败",
        )?;
        let used = le32(&buf, 16) as usize;
        let max = le32(&buf, 20) as usize;
        ensure(
            used <= max && max <= (4096 - 32) / 16 && le32(&buf, 24) == 8,
            "dm-thin 节点尺寸异常",
        )?;
        let mut items = Vec::with_capacity(used);
        for i in 0..used {
            let k = le64(&buf, 32 + i * 8);
            let v = le64(&buf, 32 + (max + i) * 8);
            ensure(
                items.last().is_none_or(|&(key, _)| key < k),
                "dm-thin 键值失序",
            )?;
            items.push((k, v));
        }
        self.recent.truncate(7);
        self.recent.insert(
            0,
            Node {
                at,
                leaf: flags == 2,
                items,
            },
        );
        Ok(&self.recent[0])
    }
    fn lookup(&mut self, pvs: &mut [Disk], mut at: u64, key: u64) -> io::Result<Option<u64>> {
        for _ in 0..32 {
            let node = self.node(pvs, at)?;
            let i = node.items.partition_point(|&(k, _)| k <= key);
            if i == 0 {
                return Ok(None);
            }
            let (actual, val) = node.items[i - 1];
            if node.leaf {
                return Ok((actual == key).then_some(val));
            }
            at = val;
        }
        Err(bad("dm-thin 索引过深或存在环"))
    }
    fn read(&mut self, pvs: &mut [Disk], mut at: u64, mut out: &mut [u8]) -> io::Result<()> {
        while !out.is_empty() {
            let offset = at % self.unit;
            let take = (out.len() as u64).min(self.unit - offset) as usize;
            if let Some(mapping) = self.lookup(pvs, self.root, at / self.unit)? {
                let phys = plus(times(mapping >> 24, self.unit)?, offset)?;
                range(phys, take as u64, self.len)?;
                read_segments(&self.data, pvs, phys, &mut out[..take])?
            } else {
                out[..take].fill(0)
            }
            at += take as u64;
            out = &mut out[take..];
        }
        Ok(())
    }
}
