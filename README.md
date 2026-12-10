# TextbookGrab

国家中小学智慧教育平台电子教材下载器。Rust + [eframe](https://github.com/emilk/egui) 桌面程序，Windows 优先。

平台的网页课本查看器是只读的：没有下载按钮，`Ctrl+P` 也被内嵌框架拦掉。本工具绕开查看器，
直接走平台公开的资源接口，把一本教材导出成 **可选中、可检索文字的 PDF**。

> ⚠️ 仅供个人学习与备课使用。教材版权归人民教育出版社及平台所有，请勿商用或二次传播。
> 本项目与平台官方无关。

## 功能

- 启动即加载完整教材目录（约 3600 条，覆盖小学 / 初中 / 高中及特殊教育），带本地缓存
- 搜索 + 学段 / 年级 / 学科 / 版本 / 册次 五级筛选，下拉框按课程顺序排列
- 勾选后单本或批量下载，选择范围跟随当前表格（换筛选即剔除已不可见的书）
- 两种输出通道，优先原版、失败自动回退：
  - **原版 PDF**（需登录令牌）：平台原生文件，含真实文字层，约 21 MB / 158 页
  - **页图合成**（免登录）：逐页高清图拼成 PDF，约 111 MB / 158 页，字是位图
- 六线程并发取页，r1 / r2 / r3 三个镜像自动轮换重试
- 中英文界面、日志分级着色、跳过已存在文件、令牌本地记住

## 构建

需要 Rust 1.88+（`edition 2024` 与 let-chains）。

```bash
cargo run --release
```

产物在 `target/release/TextbookGrab.exe`，单文件、无运行时依赖。

构建或测试遇到问题时：

```bash
# 程序还开着就去 build，exe 被占用 → 链接失败报 "拒绝访问"。先关窗口再构建。

# Windows 上编译 wgpu/naga 偶发 STATUS_STACK_BUFFER_OVERRUN 时，加大 rustc 栈
RUST_MIN_STACK=33554432 cargo build

# 被强杀过的构建会残留增量目录，之后每次构建都提示
# "error deleting lock file for incremental compilation session directory"
# 这不是代码警告，清掉即可：
rm -rf target/debug/incremental
```

## 使用

1. 启动后目录自动加载（首次约 20 秒，之后读缓存）
2. 用筛选或搜索缩小范围，勾选需要的教材
3. 选输出目录，点「下载选中」

输出文件名默认取教材标题，保存到 `%USERPROFILE%\Downloads\Textbooks`（可改）。

### 拿到文字版（可选，只需一次）

不填令牌也能用，但得到的是页图合成的位图 PDF。要文字可选中，需要粘贴一次登录令牌。
程序里点「怎么获取?」会弹出同样的步骤，代码块带一键复制，也可以照下面手动操作：

1. 浏览器登录 [basic.smartedu.cn](https://basic.smartedu.cn)，打开任意一本教材
2. `F12` → Console，粘贴执行：

   ```js
   (() => {
     const c = document.cookie.split(';').map(s => s.trim()).find(s => /^UC_TOKEN/i.test(s));
     if (!c) return 'no token cookie';
     const v = c.slice(c.indexOf('=') + 1);
     copy(v);
     return 'copied ' + v.length + ' chars';
   })()
   ```

3. 回到程序，在「登录令牌」框里粘贴，点一下别处失焦即保存

程序还会把上一次的输出目录、线程数、跳过已存在、优先原版 PDF 记在
`%APPDATA%\TextbookGrab\settings.json`，下次启动直接沿用；文件缺失或损坏时回退默认值。

令牌写入 `%APPDATA%\TextbookGrab\token.txt`，下次启动自动载入；过期时日志会出现
`HTTP 401`，重新粘一次即可。输入框里粘整条链接、整段 Cookie 或 JSON 都能自动识别。

> 为什么不能全自动：Chrome / Edge 127 起 Cookie 使用 app-bound（`v20`）加密，磁盘上的
> 密文只有浏览器本体能解；平台也不签发游客令牌。因此会话凭证必须先由用户提供一次。

## 工作原理

| 用途 | 接口 |
|---|---|
| 目录索引 | `s-file-1.ykt.cbern.com.cn/zxx/ndrs/resources/tch_material/version/data_version.json` |
| 目录分片 | 索引里返回的 4 个 `part_10x.json`（合计约 33 MB） |
| 页数 / PDF 地址 | `s-file-1…/zxx/ndrv2/resources/tch_material/details/{id}.json` 的 `ti_items` |
| 页图 | `r{1,2,3}-ndr.ykt.cbern.com.cn/edu_product/esp/assets/{id}.t/zh-CN/{ts}/transcode/image/{页}.jpg` |
| 整本 PDF | 同上但域名带 `-private`，需 `accessToken` 参数 |

两个容易踩的点，代码里都按此实现：

1. **坐标必须取自目录分片**，不能取自详情接口——详情接口的 `timestamp` 可能指向旧版资源，
   下载时不报错、页数也正常，只有翻到版权页才会发现是换版前的旧教材。
2. `custom_properties.preview` 只暴露前 49 页的 URL，**不能用它推总页数**，页数要读 `pagesize`。

页图合成使用 `pdf-writer` 把 JPEG 以 `DCTDecode` 原样嵌入，不重新编码，因此画质与平台一致。

## 项目结构

| 文件 | 职责 |
|---|---|
| `src/main.rs` | 窗口入口，`--selftest` 无界面自检分支 |
| `src/app.rs` | 界面：工具栏、教材列表、日志区、筛选与选择状态 |
| `src/catalog.rs` | 目录拉取 / 解析 / 缓存 / 排序，`Textbook` 模型与页图 URL 构造 |
| `src/worker.rs` | 下载任务：原版 PDF 通道、页数解析、线程池取页、写文件 |
| `src/pdf.rs` | JPEG 尺寸解析 + 用 `pdf-writer` 合成 A4 PDF |
| `src/config.rs` | 接口地址、UA / Referer、HTTP 客户端、令牌存储路径 |
| `src/settings.rs` | 输出目录等偏好的读写（`settings.json`） |
| `src/snippets.rs` | 令牌弹窗里的两段控制台代码 |
| `src/fonts.rs` | 注入系统 CJK 字体 |
| `src/i18n.rs` | 中英文文案 |

## 开发

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

无界面冒烟测试，会真实跑一遍「取目录 → 解析页数 → 并发下载 → 合成 PDF」：

```bash
cargo run -- --selftest
```

## 已知限制

- 目录里约 7% 的条目没有页面坐标（多为资源包类教材），列表中标 ⚠，无法下载
- 只取图片通道时体积偏大（158 页约 111 MB），换来的是零重编码画质
- 高中教材的标签把册次写进了学科位，学科筛选对高中不准，建议用搜索框
- 平台对同一本书可能保留多条年度记录，下载后建议核对版权页年份
- 原版 PDF 通道依赖登录令牌，令牌过期需重新粘贴

## English

A desktop downloader (Rust + egui) for textbooks published on China's national K-12
education platform. It reads the platform's public catalog and page-image endpoints and
writes a PDF; with a pasted session token it fetches the platform's own text-based PDF
instead. Personal study use only — textbook copyright belongs to the publisher.

## License

Source code is released under the [Apache License 2.0](LICENSE) (includes an express
patent grant). Downloaded textbook content is **not** covered by this license — the
copyright belongs to the publisher and the platform.
