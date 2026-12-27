use super::*;
const ENTRIES: &str = include_str!("../../docs/features.tsv");
const EXTRA: &str = "X1\t工具\t2\t0\t断点克隆与续传\t\tA\tb4\t备份与克隆 › 断点克隆\t故障盘 跳过 读错 坏道 救援 缺失 重试 分段 SRS\nX2\t文件\t2\t0\t导入整个文件夹\t\tB\tw6\t分区管理 › 写入文件 › 导入文件夹\t递归 目录 复制\nX3\t磁盘\t2\t0\t离线读取存储池\t\tB\tv9\t虚拟磁盘 › 存储池\tWindows Storage Spaces SPACEDB SDBB 存储空间 镜像 成员盘\nX4\t工具\t2\t0\t文件时间点\t\tA\tb5\t备份与克隆 › 文件时间点\t文件增量 历史版本 备份 比较 还原 异容 数据迁移";
#[derive(Default)]
pub(super) struct Find {
    pub open: bool,
    pub focus: bool,
    filter: String,
    category: usize,
}
impl Find {
    pub fn begin(&mut self) {
        self.open = true;
        self.focus = true;
        self.filter.clear();
        self.category = 0;
    }
    pub fn query(&mut self, text: String) {
        self.begin();
        self.filter = text;
    }
    fn matches(&self) -> Vec<[&'static str; 10]> {
        let cat = [
            "全部", "文件", "磁盘", "分区", "系统", "工具", "查看", "帮助",
        ][self.category];
        let needle = lang::search_key(&self.filter);
        let terms = needle.split_whitespace().collect::<Vec<_>>();
        let mut list: Vec<_> = ENTRIES
            .lines()
            .skip(1)
            .chain(EXTRA.lines())
            .filter_map(|line| {
                let a: [&str; 10] = line.split('\t').collect::<Vec<_>>().try_into().ok()?;
                if a[7] == "-" || self.category != 0 && a[1] != cat {
                    return None;
                }
                if terms.is_empty() {
                    return Some(a);
                }
                let text = format!("{} {} {} {} {}", a[4], a[1], a[5], a[8], a[9]).to_lowercase();
                terms.iter().all(|q| text.contains(q)).then_some(a)
            })
            .collect();
        if !terms.is_empty() {
            list.sort_by_cached_key(|a| {
                if a[4].to_lowercase().contains(&needle) {
                    0
                } else if a[8].to_lowercase().contains(&needle) {
                    1
                } else {
                    2
                }
            });
        }
        list
    }
}
impl App {
    pub(super) fn find_ui(&mut self, ctx: &eg::Context) {
        let t = self.t;
        let find = &mut self.find;
        let mut close = false;
        let mut action = None;
        let res=Modal::new(Id::new("function_finder")).frame(t.frame(20)).show(ctx,|ui|{
            let w=(ctx.screen_rect().width()-95.).clamp(490.,670.);
            ui.set_width(w);
            ui.horizontal(|ui|{
                t.section(ui,"查找功能");
                t.pill(ui,"Ctrl + K",t.muted,t.low);
                right(ui,|ui|{close|=t.mini(ui,Icon::Close,"关闭")});
            });
            let search=field(ui,&mut find.filter,w-16.,"输入功能名、快捷键或关键词，例如「恢复」「VHD」「盘符」");
            if find.focus{search.request_focus();find.focus=false}
            ui.horizontal_wrapped(|ui|{
                for (i,name) in ["全部","文件","磁盘","分区","系统","工具","查看","帮助"].iter().enumerate(){
                    if t.tab(ui,i==find.category,name){find.category=i}
                }
            });
            let found=find.matches();
            if ctx.input(|i|i.key_pressed(Key::Enter))&&let Some(first)=found.first(){action=Some(first[7]);}
            if found.is_empty(){ui.add_space(20.);t.tip(ui,loc("未找到可用入口，可缩短关键词或切换至全部分类。"));ui.add_space(20.);}
            let ht=(ctx.screen_rect().height()-284.).clamp(155.,422.);
            let mut scroll=ScrollArea::vertical().id_salt(("commands",find.category)).max_height(ht).auto_shrink([false,true]);
            if search.changed(){scroll=scroll.vertical_scroll_offset(0.);}
            ui.scope(|ui|{
                ui.spacing_mut().item_spacing.y=0.;
                scroll.show_rows(ui,57.,found.len(),|ui,range|{
                    for i in range{
                        let row=found[i];
                        let (r,res)=ui.allocate_exact_size(vec2(ui.available_width()-3.,57.),Sense::click());
                        let p=ui.painter();
                        if res.hovered()||i==0{p.rect_filled(r,7,if res.hovered(){t.tint}else{t.low});}
                        let origin=r.min+vec2(12.,17.);
                        clip(p,origin,&loc(row[4]),14.,true,t.text,w-154.);
                        clip(p,origin+vec2(0.,23.),&loc(row[8]),12.5,false,t.muted,w-141.);
                        let (status,col)=match row[6]{"B"=>("有条件",t.muted),"C"=>("Windows",t.alert),_=>("打开",t.accent)};
                        label(p,pos2(r.right()-40.,r.center().y),Align2::RIGHT_CENTER,status,font(12.5),col);
                        icon(p,Icon::Right,pos2(r.right()-20.,r.center().y),15.,t.muted);
                        if res.clicked(){action=Some(row[7])}
                        res.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(loc(row[9]));
                    }
                });
            });
            t.line(ui);
            t.tip(ui,format!("{} 个匹配项    ·    回车打开首项    ·    悬停查看适用条件    ·    只导航，不提交操作",found.len()));
        });
        if close || res.should_close() || action.is_some() {
            self.find.open = false
        }
        if let Some(dest) = action {
            self.show_feature(dest)
        }
    }
    fn show_feature(&mut self, dest: &str) {
        match dest {
            "open" => {
                if let Some(p) = file_pick() {
                    self.open(p, None, None)
                }
                return;
            }
            "home" => {
                self.go(Page::Home);
                return;
            }
            "view" => {
                self.toast("在窗口右上方打开「视图」菜单", true);
                return;
            }
            "help" => {
                self.help = true;
                return;
            }
            _ => {}
        }
        let index = dest
            .get(1..)
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or_default();
        match dest.as_bytes().first().copied().unwrap_or(0) {
            b'p' => {
                self.go(Page::Partition);
                self.edit.tab = index;
                self.edit.form = Default::default()
            }
            b'o' => self.jump_op(index),
            b'w' => {
                self.go(Page::Partition);
                self.edit.tab = 4;
                self.edit.form = Default::default();
                self.edit.form.op = index
            }
            b'f' => self.go(Page::Files),
            b'r' => {
                self.go(Page::Recovery);
                if self.browse.mode != index {
                    self.browse.reset_view();
                    self.browse.mode = index
                }
            }
            b'b' => {
                self.go(Page::Backup);
                self.storage.tab = index
            }
            b'v' => {
                self.go(Page::Virtual);
                self.storage.virtual_tab = if index == 9 { 8 } else { index.min(7) };
                if (7..=8).contains(&index) {
                    self.net.tab(index - 7)
                }
            }
            b'h' => {
                self.go(Page::Diagnose);
                self.inspect.tab = index
            }
            b'x' => {
                self.go(Page::Sectors);
                self.inspect.edit_tab = index
            }
            b's' => {
                self.go(Page::System);
                self.drives = Default::default();
                self.sys.tab = index;
                self.sys.result.clear();
                self.sys.consent = false;
            }
            _ => {}
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn menu_and_shortcuts() {
        let mut find = Find::default();
        assert_eq!(ENTRIES.lines().count(), 121);
        assert_eq!(
            ENTRIES
                .lines()
                .filter(|l| l.split('\t').nth(2) == Some("2"))
                .count(),
            104
        );
        assert!(find.matches().len() >= 110);
        find.filter = "盘符".into();
        assert_eq!(find.matches()[0][7], "s6");
        find.filter = "F11".into();
        assert!(!find.matches().is_empty());
        find.filter = "VHD".into();
        assert!(find.matches().iter().any(|a| a[7] == "s5"));
        find.filter = "购买本软件".into();
        assert!(find.matches().is_empty());
    }
}
