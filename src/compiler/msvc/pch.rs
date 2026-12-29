// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
// http://www.apache.org/licenses/LICENSE-2.0

use super::{ParsedArguments, from_local_codepage};
use crate::cache::{Cache, CacheWrite, FileObjectSource, Storage};
use crate::compiler::{CacheControl, CompileResult, DistType, c::HashKeyParams};
use crate::config::{normalize_basedirs, split_basedirs};
use crate::errors::*;
use crate::mock_command::{CommandCreatorSync, RunCommand};
use crate::util::env_var_name_matches;
use crate::util::{Digest, OsStrExt, run_input_output, strip_basedirs};
use anyhow::ensure;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;
use std::time::Instant;

fn uncached_result(output: process::Output, start: Instant) -> (CompileResult, process::Output) {
    let result = if output.status.success() {
        CompileResult::NotCacheable(DistType::NoDist, start.elapsed())
    } else {
        CompileResult::CompileFailed(DistType::NoDist, start.elapsed())
    };
    (result, output)
}

pub(super) fn sidecar(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".hash");
    name.into()
}

const FORMAT: &[u8] = b"msvc-pch-v4:";

pub(in crate::compiler) fn pch_path(
    args: &ParsedArguments,
    cwd: &Path,
    mode: &str,
) -> Option<PathBuf> {
    let mut path = None;
    let mut found = false;
    for arg in &args.unhashed_args {
        if let Some(name) = arg.split_prefix("/Fp").or_else(|| arg.split_prefix("-Fp")) {
            path = Some(cwd.join(name));
        }
        found |= arg
            .split_prefix("/")
            .or_else(|| arg.split_prefix("-"))
            .is_some_and(|flag| flag.to_string_lossy().starts_with(mode));
    }
    path.filter(|_| found)
}

fn validate(pch: &Path, sidecar: &Path) -> Result<()> {
    let key = fs::read(sidecar).context("cannot read PCH digest")?;
    ensure!(
        key.strip_prefix(FORMAT)
            .is_some_and(|digest| digest.len() == 64 && digest.iter().all(u8::is_ascii_hexdigit)),
        "invalid PCH digest format"
    );
    ensure!(
        fs::metadata(sidecar)?.modified()? >= fs::metadata(pch)?.modified()?,
        "PCH digest is older than the PCH"
    );
    Ok(())
}

pub(in crate::compiler) fn validate_consumer(pch: &Path) -> Result<()> {
    let file = sidecar(pch);
    validate(pch, &file).map_err(|reason| {
        ProcessError(process::Output {
            status: crate::util::exit_status_from_code(1),
            stdout: Vec::new(),
            stderr: format!(
                "sccache: error: {reason:#} ({}). Regenerate the PCH with sccache.\n",
                file.display()
            )
            .into_bytes(),
        })
        .into()
    })
}

pub(super) fn track_includes(
    bytes: &mut Vec<u8>,
    prefix: &str,
    hide: bool,
    cwd: &Path,
) -> Result<()> {
    let mut paths = Vec::new();
    dependencies(bytes, prefix, hide, &mut paths)?;
    for path in paths {
        crate::file_tracker::read(&cwd.join(path));
    }
    Ok(())
}

fn dependencies(
    bytes: &mut Vec<u8>,
    prefix: &str,
    hide: bool,
    paths: &mut Vec<PathBuf>,
) -> Result<()> {
    let mut kept = Vec::new();
    ensure!(!prefix.is_empty(), "missing /showIncludes prefix");
    let mut failure = None;
    for (index, line) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
        match from_local_codepage(line) {
            Ok(text) => {
                if let Some(path) = text.strip_prefix(prefix) {
                    paths.push(PathBuf::from(path.trim()));
                    if hide {
                        continue;
                    }
                }
            }
            Err(e) => {
                failure.get_or_insert_with(|| {
                    Error::from(e)
                        .context(format!("cannot decode /showIncludes line {}", index + 1))
                });
            }
        }
        if hide {
            kept.extend_from_slice(line);
        }
    }
    if hide {
        *bytes = kept;
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(())
}

fn compare_dependencies(scan: &[PathBuf], actual: &[PathBuf]) -> Result<()> {
    let index = scan.iter().zip(actual).take_while(|(a, b)| a == b).count();
    if index == scan.len() && index == actual.len() {
        return Ok(());
    }
    let scan_set: std::collections::BTreeSet<_> = scan.iter().collect();
    let actual_set: std::collections::BTreeSet<_> = actual.iter().collect();
    bail!(
        "PCH dependencies differ: scan={}, compile={}, first difference at #{}: {:?} vs {:?}; scan only: {:?}; compile only: {:?}",
        scan.len(),
        actual.len(),
        index + 1,
        scan.get(index),
        actual.get(index),
        scan_set.difference(&actual_set).take(5).collect::<Vec<_>>(),
        actual_set.difference(&scan_set).take(5).collect::<Vec<_>>()
    )
}

fn input_digest(path: &Path, roots: &[Vec<u8>]) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let normalized = strip_basedirs(&bytes, roots);
    let (digest, macros) = Digest::reader_sync_time_macros(normalized.as_ref())?;
    ensure!(
        !macros.found_time_macros(),
        "time macro in {}",
        path.display()
    );
    Ok(digest)
}

fn key_args(args: &ParsedArguments) -> Vec<OsString> {
    let mut flags = Vec::new();
    let mut iter = args.common_args.iter();
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        let flag = s.get(1..).unwrap_or_default();
        if flag == "external:I" {
            iter.next();
        } else if !flag.starts_with("Fd") {
            flags.push(arg.clone());
        }
    }
    flags.extend(
        args.preprocessor_args
            .iter()
            .filter(|a| {
                let s = a.to_string_lossy();
                let flag = s.get(1..).unwrap_or_default();
                !flag.starts_with('I') && !flag.starts_with("FI") && !flag.starts_with("imsvc")
            })
            .cloned(),
    );
    flags
}

fn pch_basedirs(env: &[(OsString, OsString)]) -> Result<Vec<Vec<u8>>> {
    let value = env
        .iter()
        .find(|(name, _)| env_var_name_matches(name, "SCCACHE_PCH_BASEDIRS"))
        .map(|(_, value)| value.as_os_str())
        .unwrap_or_default();
    normalize_basedirs(split_basedirs(
        value.to_str().context("invalid SCCACHE_PCH_BASEDIRS")?,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn prepare<T: CommandCreatorSync>(
    creator: &T,
    executable: &Path,
    cwd: &Path,
    env: &[(OsString, OsString)],
    args: &ParsedArguments,
    compiler: &str,
    prefix: &str,
) -> Result<(String, Vec<PathBuf>, Vec<u8>)> {
    let roots = pch_basedirs(env)?;
    let mut scan = creator
        .clone()
        .new_command_with_env(executable, super::without_cl_env_vars(env));
    let mut scan_args = args.clone();
    scan_args.depfile = None;
    scan_args.dependency_args = vec!["/showIncludes".into()];
    super::preprocess_cmd(&mut scan, &scan_args, cwd, false, false, true, false);
    let mut output = run_input_output(scan, None).await?;
    let mut inputs = vec![cwd.join(&args.input)];
    dependencies(&mut output.stderr, prefix, false, &mut inputs)
        .context("preliminary scan stderr")?;
    ensure!(inputs.len() > 1, "no /showIncludes dependencies");
    let includes = output
        .stderr
        .split_inclusive(|&b| b == b'\n')
        .filter(|line| from_local_codepage(line).is_ok_and(|line| line.starts_with(prefix)))
        .flatten()
        .copied()
        .collect();
    let mut flags = key_args(args);
    flags.extend(
        args.unhashed_args
            .iter()
            .filter(|arg| {
                let flag = arg.to_string_lossy();
                flag.starts_with("/Yc") || flag.starts_with("-Yc")
            })
            .cloned(),
    );
    let seed = HashKeyParams::new(compiler, args.language, &flags, FORMAT)
        .with_basedirs(&roots)
        .with_env_vars(env)
        .compute();
    let cwd = cwd.to_owned();
    let (key, inputs) = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut key = Digest::new();
        key.update(seed.as_bytes());
        for path in &inputs {
            let path = std::path::absolute(cwd.join(path))?;
            let normalized_path = {
                #[cfg(windows)]
                {
                    crate::util::normalize_win_path(path.as_os_str().as_encoded_bytes())
                }
                #[cfg(not(windows))]
                {
                    path.as_os_str().as_encoded_bytes().to_vec()
                }
            };
            let root = roots
                .iter()
                .filter(|root| normalized_path.starts_with(root.as_slice()))
                .max_by_key(|root| root.len());
            let (key_path, content_roots) = if let Some(root) = root {
                (&normalized_path[root.len()..], roots.as_slice())
            } else {
                (path.as_os_str().as_encoded_bytes(), &[][..])
            };
            key.update(&(key_path.len() as u64).to_le_bytes());
            key.update(key_path);
            key.update(input_digest(&path, content_roots)?.as_bytes());
        }
        Ok((key.finish(), inputs))
    })
    .await??;
    Ok((key, inputs, includes))
}

async fn compile<T: CommandCreatorSync>(
    creator: &T,
    executable: &Path,
    arguments: &[OsString],
    cwd: &Path,
    env: &[(OsString, OsString)],
    show_includes: bool,
) -> Result<process::Output> {
    let mut command = creator
        .clone()
        // MSBuild's Unicode output handle belongs to the wrapper process. With
        // it set, cl sends /showIncludes to that handle instead of our pipes.
        .new_command_with_env(
            executable,
            env.iter()
                .filter(|(key, _)| !env_var_name_matches(key, "VS_UNICODE_OUTPUT"))
                .cloned(),
        );
    command.current_dir(cwd).args(arguments);
    if show_includes {
        command.arg("/showIncludes");
    }
    match run_input_output(command, None).await {
        Ok(output) => Ok(output),
        Err(e) => Ok(e.downcast::<ProcessError>()?.0),
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::compiler) async fn create<T: CommandCreatorSync>(
    creator: &T,
    executable: &Path,
    arguments: &[OsString],
    cwd: &Path,
    env: &[(OsString, OsString)],
    args: &ParsedArguments,
    compiler: &str,
    prefix: &str,
    pch: PathBuf,
    storage: &dyn Storage,
    cache_control: CacheControl,
) -> Result<(CompileResult, process::Output)> {
    let start = Instant::now();
    let file = sidecar(&pch);
    if let Err(e) = fs::remove_file(&file)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e)
            .with_context(|| format!("cannot invalidate old PCH digest {}", file.display()));
    }
    // Consumers key on the actual PCH bytes even when the producer cannot be cached.
    let build = async |show_includes| {
        let output = compile(creator, executable, arguments, cwd, env, show_includes).await?;
        if output.status.success() {
            let product = pch.clone();
            let digest = file.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let input = fs::File::open(&product)
                    .with_context(|| format!("opening {}", product.display()))?;
                let hash = Digest::reader_sync(input)
                    .with_context(|| format!("hashing {}", product.display()))?;
                atomic_write(&digest, &[FORMAT, hash.as_bytes()].concat())
            })
            .await
            .context("PCH digest worker failed")?
            .with_context(|| format!("cannot generate PCH digest {}", file.display()))?;
        }
        Ok::<_, Error>(output)
    };
    let build_uncached = async || {
        let hide = crate::file_tracker::active() && !args.msvc_show_includes;
        let mut output = build(hide).await?;
        if crate::file_tracker::active() && output.status.success() {
            track_includes(&mut output.stdout, prefix, hide, cwd).context("uncached PCH stdout")?;
            track_includes(&mut output.stderr, prefix, hide, cwd).context("uncached PCH stderr")?;
        }
        Ok::<_, Error>(output)
    };
    if args
        .outputs
        .iter()
        .any(|(name, output)| *name != "obj" && !output.optional)
        || args.depfile.is_some()
        || cache_control == CacheControl::ForceNoCache
    {
        return build_uncached()
            .await
            .map(|output| uncached_result(output, start));
    }
    let (key, inputs, includes) =
        match prepare(creator, executable, cwd, env, args, compiler, prefix).await {
            Ok(prepared) => prepared,
            Err(e) => {
                let mut output = build_uncached().await?;
                output.stderr.extend_from_slice(
                    format!("sccache: creating PCH without cache: {e:#}\n").as_bytes(),
                );
                return Ok(uncached_result(output, start));
            }
        };
    let objects = [
        ("pch", pch.clone()),
        ("obj", cwd.join(&args.outputs["obj"].path)),
        ("pch_hash", file.clone()),
    ]
    .map(|(key, path)| FileObjectSource {
        key: key.into(),
        path,
        optional: false,
    });
    let pool = tokio::runtime::Handle::current();
    let lookup_enabled = cache_control != CacheControl::ForceRecache;
    if lookup_enabled && let Ok(Cache::Hit(entry)) = storage.get(&key).await {
        match entry
            .extract_objects(objects.clone(), &pool)
            .await
            .and_then(|()| validate(&pch, &file))
        {
            Ok(()) => {
                if crate::file_tracker::active() {
                    for path in &inputs {
                        crate::file_tracker::read(&cwd.join(path));
                    }
                }
                debug!("PCH cache hit: {key}");
                return Ok((
                    CompileResult::PchCacheHit,
                    process::Output {
                        status: crate::util::exit_status_from_code(0),
                        stdout: if args.msvc_show_includes {
                            includes
                        } else {
                            Vec::new()
                        },
                        stderr: Vec::new(),
                    },
                ));
            }
            Err(e) => {
                warn!("Cannot restore PCH cache entry: {e:#}");
                if let Err(e) = fs::remove_file(&file)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(e).context("cannot invalidate restored PCH digest");
                }
            }
        }
    }
    debug!("PCH cache miss: {key}");
    let hide = !args.msvc_show_includes;
    let mut output = build(hide).await?;
    let result = CompileResult::PchCompiled {
        duration: start.elapsed(),
        success: output.status.success(),
        cache_miss: lookup_enabled,
    };
    let mut paths = vec![cwd.join(&args.input)];
    let stdout = dependencies(&mut output.stdout, prefix, hide, &mut paths);
    let stderr = dependencies(&mut output.stderr, prefix, hide, &mut paths);
    if !output.status.success() {
        return Ok((result, output));
    }
    if crate::file_tracker::active() {
        // A failed cache consistency check must not discard known dependencies.
        for path in inputs.iter().chain(&paths) {
            crate::file_tracker::read(&cwd.join(path));
        }
    }
    // A PCH that generates type library headers has additional outputs to restore.
    if args
        .outputs
        .values()
        .any(|output| output.optional && cwd.join(&output.path).exists())
    {
        return Ok((result, output));
    }
    if let Err(e) = stdout
        .context("stdout")
        .and(stderr.context("stderr"))
        .and_then(|_| compare_dependencies(&inputs, &paths))
    {
        output
            .stderr
            .extend_from_slice(format!("sccache: {e:#}; skipping PCH cache\n").as_bytes());
    } else {
        let result = async {
            let entry = CacheWrite::from_objects(objects, &pool).await?;
            storage.put(&key, entry).await?;
            Ok::<_, Error>(())
        }
        .await;
        if let Err(e) = result {
            warn!("Cannot store PCH cache entry: {e:#}");
        }
    }
    Ok((result, output))
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
    tmp.write_all(data)
        .with_context(|| format!("writing {}", tmp.path().display()))?;
    tmp.persist(path)
        .with_context(|| format!("publishing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn missing_digest_fails_compilation() {
        let dir = tempfile::tempdir().unwrap();
        let pch = dir.path().join("test.pch");
        fs::write(&pch, b"pch").unwrap();
        let ProcessError(output) = validate_consumer(&pch)
            .unwrap_err()
            .downcast::<ProcessError>()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("test.pch.hash"));
    }

    #[test]
    fn sidecar_requires_product_hash_format() {
        let dir = tempfile::tempdir().unwrap();
        let pch = dir.path().join("test.pch");
        let key = sidecar(&pch);
        fs::write(&pch, b"pch").unwrap();
        let hash = Digest::reader_sync(fs::File::open(&pch).unwrap()).unwrap();
        fs::write(&key, hash.as_bytes()).unwrap();
        assert!(validate(&pch, &key).is_err());
        atomic_write(&key, &[FORMAT, hash.as_bytes()].concat()).unwrap();
        assert!(validate(&pch, &key).is_ok());
    }

    #[test]
    fn dependency_mismatch_reports_order_and_missing_paths() {
        let scan = ["a.h", "b.h"].map(PathBuf::from);
        let actual = ["b.h", "a.h", "extra.h"].map(PathBuf::from);
        let error = compare_dependencies(&scan, &actual)
            .unwrap_err()
            .to_string();
        assert!(error.contains("first difference at #1"));
        assert!(error.contains("extra.h"));
        assert!(compare_dependencies(&scan, &scan).is_ok());
    }

    #[test]
    fn ordered_includes_and_diagnostics() {
        let mut out = b"foo.cpp\r\ninc: a.h\r\ninc:  b.h\r\ninc: a.h\r\nwarning\r\n".to_vec();
        let mut paths = Vec::new();
        dependencies(&mut out, "inc: ", true, &mut paths).unwrap();
        assert_eq!(paths, ["a.h", "b.h", "a.h"].map(PathBuf::from));
        assert_eq!(out, b"foo.cpp\r\nwarning\r\n");
    }

    #[test]
    fn relocated_includes_and_time_macros() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pch.h");
        let roots = [b"/one".to_vec(), b"/two".to_vec()];
        fs::write(&file, b"#include \"/one/x.h\"").unwrap();
        let key = input_digest(&file, &roots).unwrap();
        fs::write(&file, b"#include \"/two/x.h\"").unwrap();
        assert_eq!(key, input_digest(&file, &roots).unwrap());
        fs::write(&file, b"#define FEATURE 1").unwrap();
        assert_ne!(key, input_digest(&file, &roots).unwrap());
        fs::write(&file, b"const char *t = __TIME__;").unwrap();
        assert!(input_digest(&file, &roots).is_err());
    }
}
