# Remote Mouse

## 1. 项目概览
Remote Mouse 是一款轻量级、低延迟的远程控制工具，可将移动设备（iOS/Android）通过浏览器（PWA）变为电脑的无线触控板和键盘。支持 Windows, macOS, 和 Linux。

## 2. 架构概览

项目采用 **Client-Server** 架构，手机端通过浏览器或 PWA 连接电脑端服务。

- **服务端 (`server-rs/`)**: 原生 Rust 提供 HTTP/WebSocket 服务、mDNS 发现、三平台系统输入/音量控制与系统托盘；Windows 通过独立 SYSTEM 助手 `RemoteMouseInput` 支持 UAC / 管理员窗口输入。
- **客户端 (`web-client/`)**: TypeScript / Vite 提供电脑和 TV 两种模式，共用触控板、鼠标按键、滚动及键盘输入，按场景呈现媒体控制。
- **通信**: WebSocket 发送二进制控制指令，服务端通过 JSON 返回媒体能力、执行结果和状态。

## 3. 目录地图
```text
.
├── .github/workflows/      # 多平台构建、测试与发布流程
├── server-rs/              # 原生 Rust 服务端 workspace
│   ├── assets/             # 托盘图标资源
│   └── crates/
│       ├── remote-mouse/       # 主服务端（HTTP/WS、mDNS、媒体/输入工作线程、三平台适配与托盘）
│       ├── remote-mouse-input/ # Windows UAC SYSTEM 输入助手
│       └── windows-input-proto/# Windows 命名管道协议与共享 Win32 辅助函数
├── web-client/             # TypeScript / Vite PWA 客户端
│   ├── src/
│   │   ├── core/           # 协议、WebSocket 传输、偏好与国际化
│   │   ├── input/          # 触控板、滚动条与键盘输入
│   │   ├── lang/           # 中英文文案
│   │   ├── ui/             # 电脑/TV 模式、媒体控制、音量提示、设置、状态与震动
│   │   ├── main.ts         # 页面初始化与交互协调
│   │   └── style.css       # 页面样式与主题
│   ├── public/             # PWA 图标资源
│   ├── tests/              # 客户端测试
│   ├── dist/               # 构建产物，由服务端内嵌或托管，不纳入 Git
│   ├── index.html          # 页面结构
│   └── vite.config.ts      # Vite 与 PWA 配置
├── packaging/              # 多平台打包、安装器、发布与冒烟验证
│   └── tests/              # 打包与发布测试
└── docs/                   # 中文说明与演示图片
```

## 4. 常用快速命令
### 服务端 (server-rs/)
- **开发运行**: `cargo run --manifest-path server-rs/Cargo.toml --bin RemoteMouse -- --log` (可带 `--port`, `--no-tray`, `--no-mdns`)
- **运行测试**: `cargo test --workspace --manifest-path server-rs/Cargo.toml`
- **发布构建**: `cargo build --release --manifest-path server-rs/Cargo.toml`

### 客户端 (web-client/)
- **安装依赖**: `npm install`
- **开发模式**: `npm run dev`
- **构建打包**: `npm run build`
- **运行测试**: `npm run test`

### 打包验证 (packaging/)
- **本地打包**: `uv run --project packaging python packaging/build.py`
- **打包测试**: `uv run --project packaging pytest packaging/tests`

## 5. Git Commit 规范
遵循 **Conventional Commits** 风格：`feat` / `fix` / `docs` / `style` / `refactor` / `test` / `chore`。

## 6. 约束
1. README 应该从用户的角度出发，不要添加过多技术词汇
2. 操作界面上尽量不要使用文字说明，而是通过 ui、ux 自然而然地让用户知道该怎么使用
3. PR 说明用英文，保持精简，validation 只需提供方法与结果（不需要类型检查、格式检查等）
