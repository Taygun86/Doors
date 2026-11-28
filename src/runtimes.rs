use crate::detector::DoorsGameConfig;
use crate::disks::real_user_home;
use crate::i18n::tr;
use crate::proton::{spawn_with_proton_config, wait_for_prefix_wineserver, ProtonTool};
use crate::proton_manager::build_command;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub enum RuntimeStep {
    ExeInstaller {
        filename: &'static str,
        url: &'static str,
        args: &'static [&'static str],
    },
    DirectXJun2010 {
        filename: &'static str,
        url: &'static str,
    },
    ZipExeInstaller {
        zip_filename: &'static str,
        url: &'static str,
        inner_exe: &'static str,
        args: &'static [&'static str],
    },
}

#[derive(Debug, Clone, Copy)]
pub struct RuntimePackage {
    pub id: &'static str,
    pub name: &'static str,
    pub description_key: &'static str,
    pub keywords: &'static str,
    pub popular: bool,
    pub steps: &'static [RuntimeStep],
}

pub const OFFICIAL_RUNTIMES: &[RuntimePackage] = &[
    RuntimePackage {
        id: "vcredist2022",
        name: "Visual C++ 2015–2022 (x64 & x86)",
        description_key: "Required by most modern Windows games (Unreal Engine 4/5, Unity, etc.).",
        keywords: "vcrun2022 vcruntime msvcp140 cpp c++ microsoft redist",
        popular: true,
        steps: &[
            RuntimeStep::ExeInstaller {
                filename: "VC_redist_2015_2022.x64.exe",
                url: "https://aka.ms/vs/17/release/vc_redist.x64.exe",
                args: &["/install", "/quiet", "/norestart"],
            },
            RuntimeStep::ExeInstaller {
                filename: "VC_redist_2015_2022.x86.exe",
                url: "https://aka.ms/vs/17/release/vc_redist.x86.exe",
                args: &["/install", "/quiet", "/norestart"],
            },
        ],
    },
    RuntimePackage {
        id: "directx2010",
        name: "DirectX June 2010 Redistributable",
        description_key: "Legacy DirectX 9/10/11 libraries (D3DX, XAudio, XInput).",
        keywords: "dx9 dx10 dx11 d3dx9 d3dcompiler xaudio xinput directx microsoft",
        popular: true,
        steps: &[RuntimeStep::DirectXJun2010 {
            filename: "directx_Jun2010_redist.exe",
            url: "https://download.microsoft.com/download/8/4/A/84A35BF1-DAFE-4AE8-82AF-AD2AE20B6B14/directx_Jun2010_redist.exe",
        }],
    },
    RuntimePackage {
        id: "dotnet8",
        name: ".NET Desktop Runtime 8 (LTS)",
        description_key: "Required by modern C# / .NET 8 Windows games and launchers.",
        keywords: "dotnet8 dotnet desktop c# microsoft",
        popular: true,
        steps: &[RuntimeStep::ExeInstaller {
            filename: "windowsdesktop-runtime-8-x64.exe",
            url: "https://aka.ms/dotnet/8.0/windowsdesktop-runtime-win-x64.exe",
            args: &["/install", "/quiet", "/norestart"],
        }],
    },
    RuntimePackage {
        id: "dotnet48",
        name: ".NET Framework 4.8",
        description_key: "Required by classic .NET Framework games and mod tools.",
        keywords: "dotnet48 net48 framework microsoft",
        popular: true,
        steps: &[RuntimeStep::ExeInstaller {
            filename: "NDP48-x86-x64-AllOS-ENU.exe",
            url: "https://go.microsoft.com/fwlink/?linkid=2088631",
            args: &["/q", "/norestart"],
        }],
    },
    RuntimePackage {
        id: "webview2",
        name: "Microsoft Edge WebView2 Runtime",
        description_key: "Required by modern launchers and in-game web overlays.",
        keywords: "webview2 edge browser launcher microsoft",
        popular: true,
        steps: &[RuntimeStep::ExeInstaller {
            filename: "MicrosoftEdgeWebview2Setup.exe",
            url: "https://go.microsoft.com/fwlink/p/?LinkId=2124703",
            args: &["/silent", "/install"],
        }],
    },
    RuntimePackage {
        id: "physx",
        name: "NVIDIA PhysX System Software",
        description_key: "Hardware/software physics runtime required by many PC games.",
        keywords: "physx nvidia physics",
        popular: true,
        steps: &[RuntimeStep::ExeInstaller {
            filename: "PhysX_9.21.0713_SystemSoftware.exe",
            url: "https://us.download.nvidia.com/Windows/9.21.0713/PhysX_9.21.0713_SystemSoftware.exe",
            args: &["/quiet", "/norestart"],
        }],
    },
    RuntimePackage {
        id: "openal",
        name: "OpenAL Audio Runtime",
        description_key: "3D positional audio library required by classic and indie games.",
        keywords: "openal oalinst audio sound",
        popular: true,
        steps: &[RuntimeStep::ZipExeInstaller {
            zip_filename: "oalinst.zip",
            url: "https://www.openal.org/downloads/oalinst.zip",
            inner_exe: "oalinst.exe",
            args: &["/s"],
        }],
    },
    RuntimePackage {
        id: "vcredist2013",
        name: "Visual C++ 2013 (x64 & x86)",
        description_key: "Required by older games built with Visual Studio 2013.",
        keywords: "vcrun2013 vcruntime120 msvcp120 cpp c++ microsoft",
        popular: false,
        steps: &[
            RuntimeStep::ExeInstaller {
                filename: "vcredist_2013_x64.exe",
                url: "https://aka.ms/highdpimfc2013x64enu",
                args: &["/install", "/quiet", "/norestart"],
            },
            RuntimeStep::ExeInstaller {
                filename: "vcredist_2013_x86.exe",
                url: "https://aka.ms/highdpimfc2013x86enu",
                args: &["/install", "/quiet", "/norestart"],
            },
        ],
    },
    RuntimePackage {
        id: "vcredist2012",
        name: "Visual C++ 2012 (x64 & x86)",
        description_key: "Required by older games built with Visual Studio 2012.",
        keywords: "vcrun2012 msvcp110 msvcr110 cpp c++ microsoft",
        popular: false,
        steps: &[
            RuntimeStep::ExeInstaller {
                filename: "vcredist_2012_x64.exe",
                url: "https://download.microsoft.com/download/1/6/B/16B06F60-3B20-4FF2-B699-5E9B7962F9AE/VSU_4/vcredist_x64.exe",
                args: &["/install", "/quiet", "/norestart"],
            },
            RuntimeStep::ExeInstaller {
                filename: "vcredist_2012_x86.exe",
                url: "https://download.microsoft.com/download/1/6/B/16B06F60-3B20-4FF2-B699-5E9B7962F9AE/VSU_4/vcredist_x86.exe",
                args: &["/install", "/quiet", "/norestart"],
            },
        ],
    },
    RuntimePackage {
        id: "vcredist2010",
        name: "Visual C++ 2010 SP1 (x64 & x86)",
        description_key: "Required by classic games built with Visual Studio 2010.",
        keywords: "vcrun2010 msvcp100 msvcr100 cpp c++ microsoft",
        popular: false,
        steps: &[
            RuntimeStep::ExeInstaller {
                filename: "vcredist_2010_x64.exe",
                url: "https://download.microsoft.com/download/1/6/5/165255E7-1014-4D0A-B094-B6A430A6BFFC/vcredist_x64.exe",
                args: &["/q", "/norestart"],
            },
            RuntimeStep::ExeInstaller {
                filename: "vcredist_2010_x86.exe",
                url: "https://download.microsoft.com/download/C/6/D/C6D0FD4E-9E53-4897-9B91-836EBA2AACD3/vcredist_x86.exe",
                args: &["/q", "/norestart"],
            },
        ],
    },
    RuntimePackage {
        id: "dotnet9",
        name: ".NET Desktop Runtime 9",
        description_key: "Required by newer C# / .NET 9 Windows games and tools.",
        keywords: "dotnet9 dotnet desktop c# microsoft",
        popular: false,
        steps: &[RuntimeStep::ExeInstaller {
            filename: "windowsdesktop-runtime-9-x64.exe",
            url: "https://aka.ms/dotnet/9.0/windowsdesktop-runtime-win-x64.exe",
            args: &["/install", "/quiet", "/norestart"],
        }],
    },
    RuntimePackage {
        id: "dotnet6",
        name: ".NET Desktop Runtime 6",
        description_key: "Required by C# / .NET 6 Windows games and launchers.",
        keywords: "dotnet6 dotnet desktop c# microsoft",
        popular: false,
        steps: &[RuntimeStep::ExeInstaller {
            filename: "windowsdesktop-runtime-6-x64.exe",
            url: "https://aka.ms/dotnet/6.0/windowsdesktop-runtime-win-x64.exe",
            args: &["/install", "/quiet", "/norestart"],
        }],
    },
];

pub fn get_runtimes_cache_dir() -> PathBuf {
    real_user_home().join(".cache/doors/runtimes")
}

fn download_cached(cache_dir: &Path, filename: &str, url: &str) -> anyhow::Result<PathBuf> {
    fs::create_dir_all(cache_dir)?;
    let dest = cache_dir.join(filename);
    if dest.is_file() {
        if let Ok(meta) = fs::metadata(&dest) {
            if meta.len() > 10_000 {
                return Ok(dest);
            }
        }
    }

    let part = cache_dir.join(format!("{filename}.part"));
    let _ = fs::remove_file(&part);

    let mut cmd = build_command("curl");
    cmd.arg("-fSL")
        .arg("-A")
        .arg("Doors-App")
        .arg("-o")
        .arg(&part)
        .arg(url);

    let status = cmd.status()?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        anyhow::bail!("Download failed ({url}): exit code {:?}", status.code());
    }

    let len = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if len <= 10_000 {
        let _ = fs::remove_file(&part);
        anyhow::bail!("Downloaded installer is unexpectedly small ({len} bytes)");
    }

    fs::rename(&part, &dest)?;
    Ok(dest)
}

fn run_installer_in_prefix(
    tool: &ProtonTool,
    cfg: &DoorsGameConfig,
    exe_path: &Path,
    args: &[&str],
) -> anyhow::Result<()> {
    let mut setup_cfg = cfg.clone();
    setup_cfg.umu = false;
    setup_cfg.gamescope = false;
    setup_cfg.mangohud = false;
    setup_cfg.dxvk_hud = false;
    setup_cfg.gamemode = false;
    setup_cfg.vkbasalt = false;
    setup_cfg.launch_args = args.join(" ");

    let mut child = spawn_with_proton_config(tool, &setup_cfg, Some(exe_path))?;
    let status = child.wait()?;
    wait_for_prefix_wineserver(tool, &cfg.container_dir.join("pfx"));

    // Windows installers commonly return 3010 (restart required -> 194 on POSIX 8-bit exit),
    // 1638 (newer version already installed -> 102 on POSIX), or 1641 (restart initiated -> 105).
    if status.success() || matches!(status.code(), Some(102 | 105 | 194 | 1638 | 1641 | 3010)) {
        Ok(())
    } else {
        anyhow::bail!(
            "Installer exited with code {}",
            status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        );
    }
}

fn ensure_prefix_initialized(tool: &ProtonTool, cfg: &DoorsGameConfig) -> anyhow::Result<()> {
    let sys32 = cfg.container_dir.join("pfx/drive_c/windows/system32");
    if !sys32.is_dir() {
        let res = run_installer_in_prefix(tool, cfg, Path::new("wineboot.exe"), &["-u"]);
        if !sys32.is_dir() {
            res?;
        }
    }
    Ok(())
}

fn prepare_prefix_for_runtime(pkg_id: &str, pfx_dir: &Path) {
    let exact_dlls: &[&str] = match pkg_id {
        "vcredist2022" => &[
            "concrt140.dll",
            "msvcp140.dll",
            "msvcp140_1.dll",
            "msvcp140_2.dll",
            "msvcp140_atomic_wait.dll",
            "msvcp140_codecvt_ids.dll",
            "vcruntime140.dll",
            "vcruntime140_1.dll",
            "vcruntime140_threads.dll",
            "vcamp140.dll",
            "vccorlib140.dll",
            "vcomp140.dll",
            "atl140.dll",
            "mfc140.dll",
            "mfc140u.dll",
            "mfcm140.dll",
            "mfcm140u.dll",
        ],
        "vcredist2013" => &[
            "msvcp120.dll",
            "msvcr120.dll",
            "vcomp120.dll",
            "vcamp120.dll",
            "vccorlib120.dll",
            "atl120.dll",
            "mfc120.dll",
            "mfc120u.dll",
            "mfcm120.dll",
            "mfcm120u.dll",
        ],
        "vcredist2012" => &[
            "msvcp110.dll",
            "msvcr110.dll",
            "vcomp110.dll",
            "vcamp110.dll",
            "vccorlib110.dll",
            "atl110.dll",
            "mfc110.dll",
            "mfc110u.dll",
            "mfcm110.dll",
            "mfcm110u.dll",
        ],
        "vcredist2010" => &[
            "msvcp100.dll",
            "msvcr100.dll",
            "vcomp100.dll",
            "atl100.dll",
            "mfc100.dll",
            "mfc100u.dll",
            "mfcm100.dll",
            "mfcm100u.dll",
        ],
        _ => &[],
    };

    let dx_prefixes = [
        "d3dx9_",
        "d3dx10_",
        "d3dx11_",
        "d3dcompiler_",
        "xaudio2_",
        "xinput1_",
        "xapofx1_",
        "x3daudio1_",
    ];

    if exact_dlls.is_empty() && pkg_id != "directx2010" {
        return;
    }

    for rel in ["drive_c/windows/system32", "drive_c/windows/syswow64"] {
        let dir = pfx_dir.join(rel);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let should_remove = if !exact_dlls.is_empty() {
                exact_dlls.contains(&fname.as_str())
            } else if pkg_id == "directx2010" {
                dx_prefixes.iter().any(|p| fname.starts_with(p))
                    && fs::symlink_metadata(&path)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false)
            } else {
                false
            };

            if should_remove {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn find_inner_exe(extract_dir: &Path, inner_exe: &str) -> Option<PathBuf> {
    let direct = extract_dir.join(inner_exe);
    if direct.is_file() {
        return Some(direct);
    }
    let target_lower = inner_exe.to_ascii_lowercase();
    for entry in walkdir::WalkDir::new(extract_dir)
        .max_depth(3)
        .into_iter()
        .flatten()
    {
        let p = entry.path();
        if p.is_file() {
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if name.to_ascii_lowercase() == target_lower {
                    return Some(p.to_path_buf());
                }
            }
        }
    }
    None
}

pub fn install_runtime_in_prefix<F>(
    pkg: &RuntimePackage,
    tool: &ProtonTool,
    cfg: &DoorsGameConfig,
    on_status: F,
) -> anyhow::Result<()>
where
    F: Fn(&str),
{
    let cache_dir = get_runtimes_cache_dir();

    on_status(&tr("Preparing prefix..."));
    ensure_prefix_initialized(tool, cfg)?;
    prepare_prefix_for_runtime(pkg.id, &cfg.container_dir.join("pfx"));

    for step in pkg.steps {
        match step {
            RuntimeStep::ExeInstaller {
                filename,
                url,
                args,
            } => {
                on_status(&tr("Downloading..."));
                let installer = download_cached(&cache_dir, filename, url)?;
                on_status(&tr("Installing..."));
                run_installer_in_prefix(tool, cfg, &installer, args)?;
            }
            RuntimeStep::DirectXJun2010 { filename, url } => {
                on_status(&tr("Downloading..."));
                let redist = download_cached(&cache_dir, filename, url)?;

                let dx_tmp = cfg.container_dir.join("pfx/drive_c/doors_dx_tmp");
                let _ = fs::remove_dir_all(&dx_tmp);
                fs::create_dir_all(&dx_tmp)?;

                on_status(&tr("Extracting..."));
                run_installer_in_prefix(tool, cfg, &redist, &["/Q", "/T:C:\\doors_dx_tmp"])?;

                let dxsetup = dx_tmp.join("DXSETUP.exe");
                if !dxsetup.is_file() {
                    let _ = fs::remove_dir_all(&dx_tmp);
                    anyhow::bail!("DXSETUP.exe not found after extracting DirectX package");
                }

                on_status(&tr("Installing..."));
                let res = run_installer_in_prefix(tool, cfg, &dxsetup, &["/silent"]);
                let _ = fs::remove_dir_all(&dx_tmp);
                res?;
            }
            RuntimeStep::ZipExeInstaller {
                zip_filename,
                url,
                inner_exe,
                args,
            } => {
                on_status(&tr("Downloading..."));
                let zip_path = download_cached(&cache_dir, zip_filename, url)?;

                let extract_dir = cache_dir.join("oalinst_extract");
                let _ = fs::remove_dir_all(&extract_dir);
                fs::create_dir_all(&extract_dir)?;

                on_status(&tr("Extracting..."));
                let unzip_ok = build_command("unzip")
                    .arg("-o")
                    .arg(&zip_path)
                    .arg("-d")
                    .arg(&extract_dir)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);

                if !unzip_ok {
                    let py_ok = build_command("python3")
                        .arg("-m")
                        .arg("zipfile")
                        .arg("-e")
                        .arg(&zip_path)
                        .arg(&extract_dir)
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    if !py_ok {
                        anyhow::bail!("Failed to extract {zip_filename}");
                    }
                }

                let exe_path = find_inner_exe(&extract_dir, inner_exe)
                    .ok_or_else(|| anyhow::anyhow!("{inner_exe} not found in archive"))?;

                on_status(&tr("Installing..."));
                run_installer_in_prefix(tool, cfg, &exe_path, args)?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_official_runtimes_catalog_integrity() {
        assert!(!OFFICIAL_RUNTIMES.is_empty());
        let mut ids = HashSet::new();
        let mut popular_count = 0usize;
        let mut additional_count = 0usize;

        for pkg in OFFICIAL_RUNTIMES {
            assert!(!pkg.id.is_empty());
            assert!(ids.insert(pkg.id), "Duplicate runtime id: {}", pkg.id);
            assert!(!pkg.name.is_empty());
            assert!(!pkg.description_key.is_empty());
            assert!(!pkg.steps.is_empty());

            if pkg.popular {
                popular_count += 1;
            } else {
                additional_count += 1;
            }

            for step in pkg.steps {
                match step {
                    RuntimeStep::ExeInstaller { filename, url, .. }
                    | RuntimeStep::DirectXJun2010 { filename, url }
                    | RuntimeStep::ZipExeInstaller {
                        zip_filename: filename,
                        url,
                        ..
                    } => {
                        assert!(!filename.is_empty());
                        assert!(url.starts_with("https://"), "Expected HTTPS URL: {url}");
                    }
                }
            }
        }

        assert!(popular_count > 0);
        assert!(additional_count > 0);
    }
}
