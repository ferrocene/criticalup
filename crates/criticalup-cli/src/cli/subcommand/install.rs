// SPDX-FileCopyrightText: The Ferrocene Developers
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashMap;
use std::env::current_dir;
use std::path::{Path, PathBuf};

use crate::cli::connectivity::Network;
use crate::cli::CommandExecute;
use crate::errors::Error;
use crate::errors::Error::{IntegrityErrorsWhileInstallation, PackageDependenciesNotSupported};
use crate::Context;
use clap::Parser;
use criticaltrust::integrity::IntegrityVerifier;
use criticaltrust::manifests::{Release, ReleaseArtifact, ReleaseArtifactFormat};
use criticalup_core::download_server_client::{DownloadServerClient, PackageToDownload};
use criticalup_core::project_manifest::{ProjectManifest, ProjectManifestProduct};
use criticalup_core::state::State;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{Instrument, Span};

pub const DEFAULT_RELEASE_ARTIFACT_FORMAT: ReleaseArtifactFormat = ReleaseArtifactFormat::TarXz;

/// Install the toolchain for the given project based on the manifest `criticalup.toml`
#[derive(Debug, Parser)]
pub(crate) struct Install {
    /// Path to the manifest `criticalup.toml`
    #[arg(long)]
    project: Option<PathBuf>,
    /// Reinstall products that may have already been installed
    #[arg(long)]
    reinstall: bool,
    #[clap(flatten)]
    network: Network,
    /// URL of the download server
    #[arg(long)]
    download_server_url: Option<String>,
}

impl CommandExecute for Install {
    #[tracing::instrument(level = "debug", skip_all, fields(
        project,
        %connectivity = self.network.connectivity
    ))]
    async fn execute(self, ctx: &Context) -> Result<(), Error> {
        // TODO: If `std::io::stdout().is_terminal() == true``, provide a nice, fancy progress bar using indicatif.
        //       Retain existing behavior to support non-TTY usage.

        let span = Span::current();
        let project = if let Some(project) = self.project {
            project.clone()
        } else {
            ProjectManifest::discover(&current_dir()?)?
        };
        span.record("project", tracing::field::display(project.display()));

        let state = State::load(&ctx.config).await?;

        // set to mutable,  in case a new download_server_url is set.
        let mut client = DownloadServerClient::new(&ctx.config, &state, self.network.connectivity);

        if let Some(download_server_url) = self.download_server_url {
            client.set_base_url(download_server_url);
        };
        // shadow binding, setting it back to immutable
        let client = client;

        // Parse and serialize the project manifest.
        let project_manifest = ProjectManifest::load(&project)?;

        let installation_dir = &ctx.config.paths.installation_dir;

        for product in project_manifest.products() {
            let abs_installation_dir_path = installation_dir.join(product.installation_id());

            if !abs_installation_dir_path.exists() {
                install_product_afresh(ctx, &state, &client, &project, product).await?;
            } else {
                // Check if the state file has no mention of this installation.
                let does_this_installation_exist_in_state = state
                    .installations()
                    .contains_key(&product.installation_id());
                if !does_this_installation_exist_in_state || self.reinstall {
                    // If the installation directory exists, but the State has no installation of that
                    // InstallationId, then re-run the install command and go through installation.
                    install_product_afresh(ctx, &state, &client, &project, product).await?;
                } else {
                    // If the installation directory exists AND there is an existing installation with
                    // that InstallationId, then merely update the installation in the State file to
                    // reflect this manifest/project.
                    state.update_installation_manifests(&product.installation_id(), &project)?;
                    tracing::info!("Skipping installation for product '{}' because it seems to be already installed.\n\
                        If you want to reinstall it, please run 'criticalup install --reinstall'.",
                            product.name());
                }
            }
            // Even though we do not install the existing packages again, we still need to add
            // the manifest to the state.json.
            state.persist().await?;
        }

        criticalup_core::binary_proxies::update(&ctx.config, &state, &std::env::current_exe()?)
            .await?;

        Ok(())
    }
}

#[tracing::instrument(level = "debug", skip_all, fields(
    manifest_path = %manifest_path.display(),
    installation_id = %product.installation_id(),
    release = %product.release(),
    product = %product.name(),
))]
async fn install_product_afresh(
    ctx: &Context,
    state: &State,
    client: &DownloadServerClient,
    manifest_path: &Path,
    product: &ProjectManifestProduct,
) -> Result<(), Error> {
    let product_name = product.name();
    let release = product.release();
    let installation_dir = &ctx.config.paths.installation_dir;
    let abs_installation_dir_path = installation_dir.join(product.installation_id());
    let keys = client.keys().await?;

    tracing::info!(
        "Installing product '{product_name}' ({release}) from download server '{}'",
        client.base_url()
    );

    let mut integrity_verifier = IntegrityVerifier::new(&keys);

    // Get the release manifest for the product from the server and verify it.
    let release_manifest_from_server = client
        .product_release_manifest(product_name, product.release())
        .await?;
    let verified_release_manifest = release_manifest_from_server.signed.into_verified(&keys)?;

    // criticalup 0.1, return error if any of package.dependencies is not empty.
    // We have to use manifest's Release because the information about dependencies
    // only lives in it and not in product's packages which is only a name/String.
    check_for_package_dependencies(&verified_release_manifest)?;

    let packages_to_download = get_packages_to_download(product, &verified_release_manifest)?;

    product
        .create_product_dir(&ctx.config.paths.installation_dir)
        .await?;
    // Finish channel must be opened in advance and be ready to rx; if not, the code remains sequential.
    let (finish_tx, mut finish_rx) = mpsc::channel(product.packages().len());
    let (product_name_clone, release_clone): (String, String) =
        (product_name.to_owned(), release.to_owned());

    let (install_tx, mut install_rx) = mpsc::channel(1);
    let handle: JoinHandle<Result<_, Error>> = tokio::spawn(async move {
        while let Some((package_name, package_data)) = install_rx.recv().await {
            tracing::info!(
                "Installing component '{package_name}' for '{product_name_clone}' ({release_clone})",
            );
            let files = install_one_package(&abs_installation_dir_path, package_data).await;
            finish_tx.send(files).await.map_err(|_| Error::Send("Failed to send installation complete message".into()))?;
        }
        // Tx must be dropped to indicate the end of the operation.
        drop(finish_tx);

        Ok(())
    }.instrument(Span::current()));

    for package_to_download in packages_to_download {
        let package_name = package_to_download.package.to_owned();
        let package_data = client.package(package_to_download).await?;
        install_tx
            .send((package_name, package_data))
            .await
            .map_err(|_| Error::Send("Failed to send installation begin message".into()))?;
    }
    // Tx must be dropped to indicate the end of the operation.
    drop(install_tx);

    while let Some(res) = finish_rx.recv().await {
        let files = res?;
        for (path, mode) in files {
            let buffer = &tokio::fs::read(&path).await?;
            integrity_verifier.add(path.as_ref(), mode, buffer);
        }
    }
    handle.await??; // Ensure we exit with any odd errors.

    let verified_packages = integrity_verifier
        .verify()
        .map_err(IntegrityErrorsWhileInstallation)?;

    state.add_installation(
        &product.installation_id(),
        &verified_packages,
        manifest_path,
        &ctx.config,
    )?;

    Ok(())
}

fn check_for_package_dependencies(verified_release_manifest: &Release) -> Result<(), Error> {
    for package in verified_release_manifest.packages.iter() {
        if !package.dependencies.is_empty() {
            return Err(PackageDependenciesNotSupported(package.package.clone()));
        }
    }
    Ok(())
}

async fn install_one_package(
    abs_installation_dir_path: &Path,
    package_data: Vec<u8>,
) -> Result<Vec<(PathBuf, u32)>, Error> {
    let decoder = xz2::read::XzDecoder::new(package_data.as_slice());
    let mut archive = tar::Archive::new(decoder);
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.set_unpack_xattrs(true);

    let mut files = Vec::new();

    let entries = archive.entries()?;
    for each in entries {
        let mut entry = each?;
        let entry_path = entry.path()?.into_owned();

        let extracted = entry.unpack_in(abs_installation_dir_path)?;
        if !extracted {
            return Err(Error::FailedToExtract {
                path_in_archive: entry_path,
            });
        }

        let entry_path_on_disk = abs_installation_dir_path.join(entry_path);
        if entry_path_on_disk.is_file() {
            files.push((entry_path_on_disk, entry.header().mode().unwrap()));
        }
    }

    Ok(files)
}

pub(crate) fn get_packages_to_download<'a>(
    manifest_product: &'a ProjectManifestProduct,
    verified_release_manifest: &'a Release,
) -> Result<Vec<PackageToDownload<'a>>, Error> {
    let artifacts_by_package = verified_release_manifest
        .packages
        .iter()
        .filter_map(|package| {
            package
                .artifacts
                .iter()
                .find(|artifact| artifact.format == DEFAULT_RELEASE_ARTIFACT_FORMAT)
                .map(|artifact| (package.package.as_str(), artifact))
        })
        .collect::<HashMap<&str, &ReleaseArtifact>>();
    let product = manifest_product.name();
    let release = manifest_product.release();
    let mut packages_to_download = Vec::<PackageToDownload>::new();
    for package in manifest_product.packages() {
        let package = package.as_str();
        let Some(artifact) = artifacts_by_package.get(package) else {
            return Err(Error::PackageMissingInManifest {
                product: product.to_string(),
                release: release.to_string(),
                package: package.to_string(),
            });
        };
        packages_to_download.push(PackageToDownload {
            product,
            release,
            package,
            artifact,
        });
    }
    Ok(packages_to_download)
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::tempdir;

    #[test]
    fn dependencies_check() {
        use criticaltrust::manifests::ReleasePackage;

        let dependencies = vec!["dependency_a".to_string()];

        let good = Release {
            product: "ferrocene".to_string(),
            release: "nightly-2024-02-28".to_string(),
            commit: "123".to_string(),
            packages: vec![ReleasePackage {
                package: "awesome".to_string(),
                artifacts: vec![],
                dependencies: vec![],
            }],
        };

        assert!(check_for_package_dependencies(&good).is_ok());

        let bad = Release {
            product: "ferrocene".to_string(),
            release: "nightly-2024-02-28".to_string(),
            commit: "123".to_string(),
            packages: vec![ReleasePackage {
                package: "awesome".to_string(),
                artifacts: vec![],
                dependencies,
            }],
        };

        assert!(check_for_package_dependencies(&bad).is_err());
        assert!(matches!(
            check_for_package_dependencies(&bad),
            Err(PackageDependenciesNotSupported(..))
        ));
    }

    #[tokio::test]
    async fn tar_path_traversal_protection() {
        let archive_path = std::env::current_dir()
            .unwrap()
            .join("tests/resources/path-traversing.tar.xz");
        let archive_content = tokio::fs::read(archive_path).await.unwrap();
        let destination = tempdir().unwrap();
        let destination_path = destination.path();
        let result = install_one_package(destination_path, archive_content).await;
        match result {
            Err(Error::FailedToExtract { path_in_archive }) => {
                assert_eq!(path_in_archive, PathBuf::from("../file-in-parent-dir"))
            }
            _ => panic!("unexpected result: {result:#?}"),
        }
    }
}
