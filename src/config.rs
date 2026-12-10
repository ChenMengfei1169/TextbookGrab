//! Shared network constants and the blocking HTTP client used by every call.

use std::time::Duration;

/// The platform rejects unknown clients, so every request poses as a normal browser.
pub const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// Referer the platform's own front end sends; some endpoints answer 403 without it.
pub const PLATFORM_REFERER: &str = "https://basic.smartedu.cn/";

/// Small document that maps a module version to the catalogue shard URLs.
pub const CATALOG_VERSION_URL: &str =
    "https://s-file-1.ykt.cbern.com.cn/zxx/ndrs/resources/tch_material/version/data_version.json";

/// Per-book metadata endpoint. Used only to read the authoritative page count.
/// Textbook list page, used by the "how do I get a token" dialog.
pub const PLATFORM_PAGE: &str = "https://basic.smartedu.cn/tchMaterial";

pub const BOOK_DETAILS_URL: &str =
    "https://s-file-1.ykt.cbern.com.cn/zxx/ndrv2/resources/tch_material/details";

/// Page images are served as `r{1,2,3}-ndr` mirrors with identical content.
pub const MIRROR_HOSTS: [&str; 3] = ["r1-ndr", "r2-ndr", "r3-ndr"];

const METADATA_TIMEOUT: Duration = Duration::from_secs(180);
const PAGE_TIMEOUT: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Catalog shards are ~10 MB each, so they get a generous timeout.
pub fn build_metadata_client() -> reqwest::Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(BROWSER_USER_AGENT)
        .timeout(METADATA_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
}

/// Page images are small; a shorter timeout keeps a dead mirror from stalling a job.
pub fn build_page_client() -> reqwest::Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(BROWSER_USER_AGENT)
        .timeout(PAGE_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
}

/// Where the session token is remembered between runs. Kept outside the repository so a
/// stray `git add` can never publish somebody's credentials.
pub fn token_path() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .map(|base| base.join("TextbookGrab").join("token.txt"))
}
