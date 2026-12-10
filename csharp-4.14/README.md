# csharp-4.14 —— 旧的 C++ 实现（存档）

这里是 RBTray 4.14 的 C++ 源码、原版解决方案与当年编出的 `x64/`、`x86/` 二进制，以及 C# 写的安装器 `Setup.cs`。**不再维护**，只在需要回看老实现时用。

- 想用程序：去 [Releases](https://github.com/Jonah-77/rbtray/releases/tag/v5.0.0-rust) 下 Rust 版的 `RBTray-x64.zip` / `RBTray-x86.zip`。
- 想看 4.14 的简体中文汉化（桌面菜单、关于对话框全中文，改了 `RBTray.cpp` 与 `RBTray.rc`）：在 `zh-CN` 分支。
- 想改代码：Rust 工程在 [`rust/`](../rust/)，主程序和钩子 DLL 两个 crate。

这堆文件当年是放在仓库根目录的，Rust 版接管后整体挪进这里，`git mv` 保留了历史。`Setup.cs` 里引用的路径是相对它自己所在位置的，因此**单独编译安装器要把 `x64/`、`x86/` 一起看**；只跑主程序不需要碰这里。

图标 `RBTray.ico` 留在仓库根目录——Rust 版的构建脚本（`rust/rbtray/build.rs`）会把它编进 exe，窗口和托盘图标都从这一份解析。
