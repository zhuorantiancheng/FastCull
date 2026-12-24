use eframe::egui;
use fastcull::{session::Session, xmp::Updates};
use std::{
    path::PathBuf,
    sync::{Arc, RwLock, mpsc},
};

pub enum Result {
    Rated {
        rating: u8,
        saved: Vec<usize>,
        failed: usize,
        error: Option<String>,
    },
    Recycled {
        removed: Vec<usize>,
        error: Option<String>,
    },
}

pub struct Job {
    pub title: String,
    pub result: mpsc::Receiver<Result>,
}

fn spawn(
    ctx: &egui::Context,
    title: String,
    work: impl FnOnce() -> Result + Send + 'static,
) -> std::io::Result<Job> {
    let ctx = ctx.clone();
    let (sender, result) = mpsc::channel();
    std::thread::Builder::new()
        .name("photo-files".into())
        .spawn(move || {
            let _ = sender.send(work());
            ctx.request_repaint();
        })?;
    Ok(Job { title, result })
}

pub fn rate(
    ctx: &egui::Context,
    indices: Vec<usize>,
    rating: u8,
    locations: Arc<Vec<RwLock<PathBuf>>>,
    session: Option<Arc<Session>>,
) -> std::io::Result<Job> {
    let title = format!("正在修改 {} 张照片的星级", indices.len());
    spawn(ctx, title, move || {
        let updates = Updates {
            rating: Some(rating),
            ..Default::default()
        };
        let mut saved = Vec::new();
        let mut failed = 0;
        let mut error = None;
        for index in indices {
            let path = locations[index].read().unwrap_or_else(|e| e.into_inner());
            let result = (|| -> anyhow::Result<()> {
                anyhow::ensure!(path.is_file(), "照片已移走或无法读取");
                if let Some(session) = &session {
                    session.initialize(index).map_err(anyhow::Error::msg)?;
                }
                crate::cache::write_xmp(&path, &updates)?;
                saved.push(index);
                if let Some(session) = &session {
                    session
                        .record(index, &updates)
                        .map_err(|e| e.context("星级已写盘，但 LR 会话记录未能保存"))?;
                }
                Ok(())
            })();
            if let Err(e) = result {
                failed += 1;
                let detail = format!("{}：{e:#}", path.display());
                log::error!("batch rating {detail}");
                error.get_or_insert(detail);
            }
        }
        Result::Rated {
            rating,
            saved,
            failed,
            error,
        }
    })
}

pub fn recycle(ctx: &egui::Context, items: Vec<(usize, PathBuf)>) -> std::io::Result<Job> {
    let title = format!("正在把 {} 张照片移到回收站", items.len());
    spawn(ctx, title, move || {
        let paths: Vec<_> = items.iter().map(|(_, path)| path.clone()).collect();
        let outcome = fastcull::recycle::photos(&paths);
        let removed = outcome
            .removed
            .into_iter()
            .map(|index| items[index].0)
            .collect();
        Result::Recycled {
            removed,
            error: outcome.error,
        }
    })
}
