//! 回收站后端集成测试：真实走一遍 删除→列出→还原→冲突→彻底删除→清空 全流程
//!
//! 注意：测试会使用本机当前用户的真实回收站，并在开始和结束时清空它。

use std::fs;
use std::path::PathBuf;

use recycle_bin::backend;

fn tmp_root() -> PathBuf {
    let p = std::env::temp_dir().join(format!("recyclebin_smoke_{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn find<'a>(snap: &'a backend::Snapshot, name: &str) -> Option<&'a backend::Item> {
    snap.items.iter().find(|i| i.name == name)
}

#[test]
fn recycle_bin_flow() {
    let root = tmp_root();

    // ---------- 准备测试文件 ----------
    let f1 = root.join("测试文档.txt");
    fs::write(&f1, vec![b'A'; 1234]).unwrap();

    let folder = root.join("素材文件夹");
    fs::create_dir_all(folder.join("二级目录")).unwrap();
    fs::write(folder.join("a.bin"), vec![0u8; 1000]).unwrap();
    fs::write(folder.join("二级目录").join("b.bin"), vec![1u8; 2500]).unwrap();

    let f2 = root.join("截屏 2026-12-27.png");
    fs::write(&f2, vec![2u8; 4096]).unwrap();

    // ---------- 起点：清空回收站 ----------
    let before = backend::list_snapshot().expect("读取回收站失败");
    let before_bytes: u64 = before.items.iter().map(|i| i.size_bytes()).sum();
    let (out, snap) = backend::do_empty(before.items.len(), before_bytes);
    assert!(out.message.is_none(), "清空失败: {:?}", out.message);
    assert!(snap.unwrap().items.is_empty());

    // ---------- 送入回收站 ----------
    trash2::delete(&f1).unwrap();
    trash2::delete(&folder).unwrap();
    trash2::delete(&f2).unwrap();

    let snap = backend::list_snapshot().expect("读取回收站失败");

    let i1 = find(&snap, "测试文档.txt").expect("文件1应在回收站").clone();
    assert_eq!(i1.bytes, Some(1234));
    assert!(!i1.is_dir);
    assert!(i1.deleted.is_some());
    assert_eq!(
        i1.parent.to_lowercase(),
        root.to_string_lossy().to_lowercase()
    );

    let mut idir = find(&snap, "素材文件夹").expect("文件夹应在回收站").clone();
    assert!(idir.is_dir);
    backend::ensure_dir_size(&mut idir);
    assert_eq!(idir.entries, Some(2), "第一层条目数应为 2（a.bin + 二级目录）");
    assert_eq!(idir.bytes, Some(3500), "递归大小应为 3500");

    let i2 = find(&snap, "截屏 2026-12-27.png").expect("文件2应在回收站").clone();
    assert_eq!(i2.bytes, Some(4096));

    // ---------- 还原单个文件 ----------
    let (out, snap) = backend::do_restore(vec![i1]);
    assert!(out.message.is_none(), "还原失败: {:?}", out.message);
    assert_eq!(out.success, 1);
    let snap = snap.expect("操作后刷新失败");
    assert!(find(&snap, "测试文档.txt").is_none());
    assert_eq!(fs::read(&f1).unwrap().len(), 1234);

    // ---------- 冲突：原位置已有同名文件 ----------
    trash2::delete(&f1).unwrap();
    fs::write(&f1, b"blocker").unwrap();
    let snap = backend::list_snapshot().unwrap();
    let i1b = find(&snap, "测试文档.txt").unwrap().clone();
    let (out, snap) = backend::do_restore(vec![i1b]);
    assert!(out.message.is_some(), "应提示冲突");
    assert_eq!(out.success, 0);
    assert_eq!(out.keep_selected.len(), 1);
    assert_eq!(fs::read(&f1).unwrap(), b"blocker", "冲突文件不应被覆盖");
    let snap = snap.expect("操作后刷新失败");
    assert!(find(&snap, "测试文档.txt").is_some(), "冲突后仍在回收站");

    // ---------- 解除冲突后重试还原 ----------
    fs::remove_file(&f1).unwrap();
    let snap = backend::list_snapshot().unwrap();
    let i1c = find(&snap, "测试文档.txt").unwrap().clone();
    let (out, snap) = backend::do_restore(vec![i1c]);
    assert!(out.message.is_none(), "重试还原失败: {:?}", out.message);
    assert_eq!(out.success, 1);
    assert_eq!(fs::read(&f1).unwrap().len(), 1234);
    let snap = snap.expect("操作后刷新失败");
    assert!(find(&snap, "测试文档.txt").is_none());

    // ---------- 彻底删除文件夹 ----------
    let idir = find(&snap, "素材文件夹").expect("文件夹仍在回收站").clone();
    let (out, snap) = backend::do_purge(vec![idir]);
    assert!(out.message.is_none(), "彻底删除失败: {:?}", out.message);
    assert_eq!(out.success, 1);
    assert_eq!(out.freed_bytes, 3500);
    let snap = snap.expect("操作后刷新失败");
    assert!(find(&snap, "素材文件夹").is_none());
    assert!(!folder.exists());

    // ---------- 清空回收站 ----------
    let before_bytes: u64 = snap.items.iter().map(|i| i.size_bytes()).sum();
    let (out, snap) = backend::do_empty(snap.items.len(), before_bytes);
    assert!(out.message.is_none(), "清空失败: {:?}", out.message);
    let snap = snap.expect("操作后刷新失败");
    assert!(
        snap.items.is_empty(),
        "清空后应为空，剩余: {:?}",
        snap.items.iter().map(|i| &i.name).collect::<Vec<_>>()
    );
    assert!(!f2.exists());

    // 清理临时目录
    let _ = fs::remove_dir_all(&root);
}