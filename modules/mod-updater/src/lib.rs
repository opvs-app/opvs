pub mod apply;
pub mod catalog;
pub mod download;
pub mod github;
pub mod version;

pub use apply::{
    apply_staged_files_with_rollback, cleanup_post_update, parse_updater_cli_args,
    prepare_downloaded_update, resolve_portable_staging_root, run_portable_update_helper,
    should_preserve_existing_target, spawn_prepared_update, take_last_update_error, PreparedUpdate,
    UpdaterCliAction, CLI_APPLY_UPDATE, CLI_POST_UPDATE_CLEANUP, LAST_UPDATE_ERROR_FILE,
    UPDATER_HELPER_EXE,
};
pub use catalog::{
    build_catalog_view, enrich_registry_with_upstreams, fetch_catalog_registry,
    install_catalog_item, install_verified_catalog_archive, load_cached_registry,
    load_catalog_state, parse_and_validate_registry, resolve_catalog_target_path,
    resolve_catalog_url, resolve_upstream_github_entry_from_url, save_catalog_state,
    uninstall_catalog_item, validate_catalog_id, validate_catalog_target_rel_path, CatalogEntry,
    CatalogFetchOutcome, CatalogInstallReport, CatalogItemStatus, CatalogKind,
    CatalogPackageFormat, CatalogRegistry, CatalogStateFile, CatalogViewItem,
    InstalledCatalogEntry, UpstreamGitHubRelease, CATALOG_SCHEMA_VERSION, DEFAULT_CATALOG_URL,
};
pub use download::{
    build_download_client, build_http_client, download_to_file, extract_zip_file_safe,
    is_allowed_download_url, normalize_sha256_hex, sha256_bytes, sha256_file, DownloadOptions,
    DownloadProgress, DownloadResult, ExtractReport, DEFAULT_MAX_DOWNLOAD_BYTES,
    DEFAULT_MAX_UNPACKED_BYTES, UPDATER_USER_AGENT,
};
pub use github::{
    check_github_releases, check_github_releases_from_url, normalize_github_repo, parse_sha256sums,
    ReleaseAssetInfo, ReleaseUpdate, UpdateArtifactKind, UpdateCheckOutcome, DEFAULT_GITHUB_REPO,
};
pub use version::{is_newer_catalog_version, is_newer_version, meets_min_version, SemVer};
