# RBTray · Rust 实现

C++ 版（v4.14 简体中文版）的 Rust 重写，行为和原来的对齐：把窗口收进系统托盘，托盘图标左键还原、右键出菜单。

放在 `rust/` 下，不动仓库里原有的 C++ 源码与二进制。想用哪个版本都行，别同时跑——两个都会注册同一个热键。

## 三种触发方式（容易踩错的地方）

| 动作 | 说明 |
| --- | --- |
| 右键点**窗口的最小化按钮** | 主路径，任意正常窗口都吃 |
| `Shift` + 右键点**标题栏** | 有些窗口没有可点的小按钮，用这个 |
| `Ctrl+Alt+↓` | 前台窗口；被显卡驱动占用时自动退到 `Ctrl+Alt+M`，两个都被占就不启用 |

普通右键点标题栏**不会**最小化——那是系统菜单，原版也刻意没抢。程序里的「关于」会显示当前实际生效的热键。

## 自查

`RBTray.exe --diag` 不建窗口、不驻留，把加载 DLL、装钩子、注册热键的真实结果和错误码写进同目录 `rbtray-diag.txt`。报错先看这个文件。

## 为什么是两个产物

RBTray 靠 `SetWindowsHookEx` 把钩子 DLL 注入到**每个**进程里。系统只允许同位数注入，所以 32 位程序必须由 32 位 DLL 来钩。原版就同时发 x86 / x64 两套，这里保持一致：

| 产物 | 说明 |
| --- | --- |
| `RBTray.exe` + `RBHook.dll` | 主程序 + 注入钩子，两个文件必须放同一目录 |
| `x86/` | 32 位版本，给 32 位程序用 |

## 构建

```bash
# 64 位
cargo build --release

# 32 位（需要先 rustup target add i686-pc-windows-msvc）
cargo build --release --target i686-pc-windows-msvc
```

产物在 `target/<triple>/release/`：`RBTray.exe`、`RBHook.dll`。

## 结构

```
rust/
  Cargo.toml          workspace
  rbtray/             主程序（隐藏窗口 + 托盘槽位 + 菜单 + 热键）
  rbhook/             钩子 DLL（cdylib，导出 RegisterHook / UnRegisterHook）
```

两个 crate 分开是必须的：钩子代码要被注入到别人的进程里，不能和主程序编在一起。

## 和 C++ 版的差异

- **「关于」改成消息框**。原版用 `IDD_ABOUT` 对话框资源，Rust 侧加载 `.rc` 资源要额外挂 build 脚本，收益不大，改成 `MessageBoxW`，文字一致。
- **exe 没塞图标**。原版图标在 `RBTray.rc` 里；要给 Rust 版加图标，得引 `embed-resource` 之类的构建依赖，暂未做。
- **安装器（`Setup.cs`）没重写**。那是个 C# 写的安装/卸载程序，和主功能无关，仍是原样。
- 其余逻辑逐条对齐，包括原版修过的「关闭窗口后托盘图标残留」：用 200ms 一次的位图复查，30 秒封顶，空闲时零 timer。

## 32 位踩到的两个坑（留给以后）

1. `GetClassLongPtrW` 在 x86 上是宏、不存在，要落到 `GetClassLongW`。
2. `NOTIFYICONDATAW` 在 x86 下是 `packed(1)`，对字段取引用会报「未对齐」，写 `szTip` 只能走 `addr_of_mut!` 裸指针。

## 许可证

GPL-2.0-or-later，跟上游一致。
