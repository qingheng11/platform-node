use super::*;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

type Staged = Vec<(Temporary, PathBuf)>;

fn artifact_client<'a>(
    client: &'a mut Option<Client>,
    paths: &Paths,
    recipe: &Recipe,
) -> Result<&'a Client, String> {
    if client.is_none() {
        *client = Some(super::client(paths, recipe)?);
    }
    client
        .as_ref()
        .ok_or_else(|| "制品客户端初始化失败。".to_owned())
}

pub(super) async fn stage_missing(
    paths: &Paths,
    recipe: &Recipe,
    missing: Vec<(usize, &Asset<'_>)>,
    report: &mut Report,
    progress: bool,
) -> Result<Staged, InstallError> {
    let mut client = None;
    let mut staged = Vec::new();
    let mut groups = BTreeMap::<&str, Vec<(usize, &Asset<'_>)>>::new();
    let mut direct = Vec::new();
    for (index, asset) in missing {
        if let Some(archive) = &asset.source.archive {
            groups.entry(archive).or_default().push((index, asset));
        } else {
            direct.push((index, asset));
        }
    }
    if let Some(name) = recipe.ticketed_archive.as_deref() {
        if let Some(assets) = groups.remove(name) {
            // A short-lived ticket is consumed before starting a large GGUF.
            staged.extend(
                stage_archive(paths, recipe, &mut client, name, &assets, report, progress).await?,
            );
        }
    }
    for (index, asset) in direct {
        let is_model = asset.staging_parent == paths.models;
        let public_client = if is_model {
            modelscope_client(recipe)?
        } else {
            None
        };
        let download = match &public_client {
            Some(public) => public,
            None => artifact_client(&mut client, paths, recipe)?,
        };
        let temp = fetch(download, asset, &index.to_string(), progress).await?;
        // Only the final plan makes a new installation visible.
        if is_model {
            publish(&temp, &asset.target)?;
        } else {
            staged.push((temp, asset.target.clone()));
        }
        report.downloaded_bytes += asset.source.size_bytes;
    }
    for (name, assets) in groups {
        staged.extend(
            stage_archive(paths, recipe, &mut client, name, &assets, report, progress).await?,
        );
    }
    Ok(staged)
}

async fn stage_archive(
    paths: &Paths,
    recipe: &Recipe,
    client: &mut Option<Client>,
    name: &str,
    assets: &[(usize, &Asset<'_>)],
    report: &mut Report,
    progress: bool,
) -> Result<Staged, InstallError> {
    let source = &recipe.archives[name];
    let cache = paths.state.join("Content/Archives");
    private_fs::ensure_directory(&cache)?;
    let format = source.format.unwrap_or_default();
    let extension = match format {
        ArchiveFormat::Zip => "zip",
        ArchiveFormat::TarGz => "tar.gz",
    };
    let archive = Asset {
        target: cache.join(format!("{}.{extension}", source.sha256)),
        staging_parent: &cache,
        source,
        magic: None,
        executable: false,
    };
    if !archive.reused()? {
        let ticketed = recipe.ticketed_archive.as_deref() == Some(name);
        if ticketed && source.url.is_none() {
            return Err(InstallError::RuntimeTicketRequired);
        }
        let temp = match fetch(
            artifact_client(client, paths, recipe)?,
            &archive,
            "package",
            progress,
        )
        .await
        {
            Err(InstallError::Http(
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN,
            )) if ticketed => return Err(InstallError::RuntimeTicketRequired),
            result => result?,
        };
        publish(&temp, &archive.target)?;
        report.downloaded_bytes += source.size_bytes;
    }
    if progress {
        eprintln!("正在校验并提取环境包 {name} 的 {} 个文件。", assets.len());
    }
    Ok(extract(&archive.target, format, assets).await?)
}

#[derive(Serialize)]
struct Output<'a> {
    member: &'a str,
    size: u64,
    output: PathBuf,
}

async fn extract(
    archive: &Path,
    format: ArchiveFormat,
    assets: &[(usize, &Asset<'_>)],
) -> Result<Staged, String> {
    let mut staged = Vec::new();
    let mut outputs = Vec::new();
    for (index, asset) in assets {
        let (tmp, _file) = stage_file(asset.staging_parent, &index.to_string())?;
        outputs.push(Output {
            member: asset.source.member.as_deref().ok_or("缺少归档成员。")?,
            size: asset.source.size_bytes,
            output: tmp.0.clone(),
        });
        staged.push((tmp, asset.target.clone()));
    }
    space(
        assets[0].1.staging_parent,
        outputs.iter().map(|item| item.size).sum(),
    )?;
    let request =
        serde_json::to_vec(&serde_json::json!({"path": archive, "format":format,"items":outputs}))
            .map_err(|_| "无法构建归档成员清单。")?;
    let mut cmd = tokio::process::Command::new("/usr/bin/python3");
    cmd.args(["-I", "-S", "-B", "-c", include_str!("../pull_archive.py")])
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: only async-signal-safe syscalls between fork and exec. The parent
    // check handles a parent killed before the death signal could be installed.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 || libc::getppid() != parent
            {
                return Err(io::Error::from_raw_os_error(libc::EINTR));
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|_| "无法启动本机 Python 3 归档读取器。")?;
    let completed = tokio::time::timeout(Duration::from_secs(1800), async {
        let mut stdin = child.stdin.take().ok_or("归档读取器输入不可用。")?;
        stdin.write_all(&request).await.map_err(io_error)?;
        drop(stdin);
        child.wait().await.map_err(io_error)
    })
    .await
    .map_err(|_| "归档提取超时。")??;
    if !completed.success() {
        return Err("归档格式、成员类型、长度或校验无效。".into());
    }
    for ((tmp, _), (_, asset)) in staged.iter().zip(assets) {
        let file = private_fs::open_file(&tmp.0, false)?;
        if file.metadata().map_err(io_error)?.len() != asset.source.size_bytes {
            return Err("归档成员长度不符。".into());
        }
        local_model::verify_file(&tmp.0, &asset.source.sha256, asset.magic, true)?;
        if asset.executable {
            file.set_permissions(fs::Permissions::from_mode(0o700))
                .map_err(io_error)?;
        }
        file.sync_all().map_err(io_error)?;
    }
    Ok(staged)
}
