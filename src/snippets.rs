//! Console snippets offered by the token dialog.
//!
//! They live here rather than inline in the UI so the dialog and the README can be kept
//! in step, and so the copy button always copies exactly what is displayed.

/// Reads the platform's session cookie and puts the token on the clipboard.
pub const TOKEN_COPY_JS: &str = r#"(() => {
  const c = document.cookie.split(';').map(s => s.trim()).find(s => /^UC_TOKEN/i.test(s));
  if (!c) return 'no token cookie';
  const v = c.slice(c.indexOf('=') + 1);
  copy(v);
  return 'copied ' + v.length + ' chars';
})()"#;

/// Reports the shape of the cookie without revealing its value, for troubleshooting.
pub const TOKEN_DIAG_JS: &str = r#"(() => {
  const c = document.cookie.split(';').map(s => s.trim()).find(s => /^UC_TOKEN/i.test(s)) || '';
  const v = c.slice(c.indexOf('=') + 1);
  return JSON.stringify({
    len: v.length,
    startsWithBrace: v.startsWith('{'),
    hasColon: v.includes(':'),
    hasAccessToken: v.includes('access_token'),
    prefix: v.slice(0, 3)
  });
})()"#;
