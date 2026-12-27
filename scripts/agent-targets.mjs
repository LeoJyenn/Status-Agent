// One matrix for local builds, merged artifacts, and GitHub releases.
// 本地构建、合并制品与 GitHub 发布共用同一份平台表。
/**
 * The matrix. `key` is the installer-facing name; `triple` is the Rust target.
 *
 * Windows and macOS are built natively only when running on that host - cargo
 * cannot cross-compile to them without the platform SDK, which is a much
 * heavier dependency than the Zig linker the Linux targets need. So on a
 * Linux CI runner the matrix produces the Linux artifacts and skips the rest
 * with a printed note, rather than failing the whole build.
 * 构建矩阵中的 key 面向安装器，triple 是 Rust 目标。Windows 和 macOS 需要各自的 SDK，
 * 其依赖比 Linux 目标使用的 Zig 链接器重，因此仅在对应主机上原生构建。
 * Linux CI 会构建 Linux 制品，跳过其他平台并输出提示，而非使整个构建失败。
 */
export const TARGETS = [
  { key: 'linux-x86_64', triple: 'x86_64-unknown-linux-musl', ext: '', hostOs: 'linux', static: true },
  { key: 'linux-aarch64', triple: 'aarch64-unknown-linux-musl', ext: '', hostOs: 'linux', static: true },
  { key: 'linux-armv7', triple: 'armv7-unknown-linux-musleabihf', ext: '', hostOs: 'linux', static: true },
  { key: 'windows-x86_64', triple: 'x86_64-pc-windows-msvc', ext: '.exe', hostOs: 'win32', static: false },
  { key: 'darwin-x86_64', triple: 'x86_64-apple-darwin', ext: '', hostOs: 'darwin', static: false },
  { key: 'darwin-aarch64', triple: 'aarch64-apple-darwin', ext: '', hostOs: 'darwin', static: false },
];
