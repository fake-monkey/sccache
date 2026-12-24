# sccache 中文使用说明

本仓库的 `custom` 分支支持在 Windows 上通过 CMake、Ninja 和 MSVC 使用本机 PCH 缓存。

## 安装

准备 Rust 1.91 或更高版本，以及 Visual Studio C++ 生成工具。在仓库根目录切换到 `custom` 分支，然后安装。

```powershell
git switch custom
cargo install --path . --locked --force
(Get-Command sccache).Source
sccache --version
```

`--force` 会替换 Cargo 安装目录里的现有 sccache。如果程序正在使用中，先结束相关构建，并执行 `sccache --stop-server` 后再安装。

## 使用

工程使用 Ninja 和 MSVC，并已配置 PCH。将 CMake 变量 `CMAKE_CXX_COMPILER_LAUNCHER` 设为 `sccache`，然后沿用工程现有的配置和构建流程。

为同时发挥 PCH 和业务 OBJ 的跨路径复用能力，在构建环境中设置以下变量。目录使用绝对路径，Windows 下多个目录用分号分隔。

| 环境变量 | 取值 |
|---|---|
| `SCCACHE_PCH_BASEDIRS` | 当前工程的源码根目录与构建根目录，即 `CMAKE_SOURCE_DIR` 和 `CMAKE_BINARY_DIR` |
| `SCCACHE_BASEDIRS` | 当前工程的源码根目录、构建根目录，以及本次构建使用的依赖头文件搜索目录，包括 Conan 包的头文件搜索目录 |
| `SCCACHE_DIRECT` | 设为 `true`，启用直接缓存模式 |

换目录构建时，两个路径变量都使用本次构建的实际目录。PCH 依赖的第三方头文件及其传递依赖应位于源码根和构建根之外。

## 构建时会发生什么

预编译头通常会沿用已有结果。预编译头文件本身有修改，或它引用的依赖包更新，导致头文件内容或安装路径变化时，PCH 会重新编译。

PCH 更新后，使用它的业务代码通常也需要重新编译。PCH 保持不变时，修改某个 CPP 或它依赖的头文件，通常只影响相关编译任务的缓存。仅业务头文件换了目录时，配置好 `SCCACHE_BASEDIRS` 且编译输入等价，仍可复用缓存。

PCH 缓存适用于同一台机器上的单一本地磁盘缓存。重复构建时，Ninja 可能直接跳过编译。要观察缓存命中，可以保留 sccache 缓存，清理构建产物后重建，再查看 `sccache --show-stats`。

`PCH cache hits` 和 `PCH cache misses` 分别统计 PCH 缓存的命中和未命中。Ninja 跳过 PCH 创建时，这两项保持不变。业务代码的缓存命中仍看 `Cache hits`。
