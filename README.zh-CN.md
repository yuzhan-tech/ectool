# ectool

[English](README.md) | 简体中文

`ectool` 面向 EigenComm 芯片，提供通用烧录与 UniLog 解码功能。固件包按内容
验证，支持已确认的 fcelf `.binpkg`、`.hbinpkg` 布局，不依赖扩展名。
`.soc` 等厂商外层压缩包不能直接作为固件包输入。

## 构建与迁移

```sh
cargo build --release
```

可执行文件位于 `target/release/ectool`。命令和选择方式的变化详见
[从旧版本升级](#从旧版本升级)。

## 设备选择与地址

下载端口自动发现仅识别 EigenComm `17D1:0001`。AT 和 UniLog 串口必须由
调用者显式指定。所有需要加载 AgentBoot 的操作都要求提供匹配芯片、版本和
传输方式的 `--agentboot`，项目不附带 AgentBoot 二进制。

地址数值原样传递，由代理按其内存映射和 Flash 容量校验。erase 和 dump 使用
内存映射地址（主 Flash 位于 `0x00800000`），地址本身决定访问哪块 Flash，
擦除范围必须 4 KiB 对齐。

每条命令都会加载 AgentBoot，并在完成后重启设备。要在同一个 AgentBoot 会话中
运行多条命令，请使用 `ectool shell`（见[交互式 shell](#交互式-shell)）。

`--timeout` 只按每 100 ms 轮询系统端口枚举。USB 转 UART 适配器已枚举时，即使模组
断电也会立即返回；它不控制 BootROM 同步或整个操作的总时长。USB 转 UART 的外部流程
应为：让设备进入下载模式、等待配置的延时、再启动下载。端口发现不负责启动就绪策略。

## 检查与烧录固件包

```sh
ectool inspect firmware.hbinpkg
```

检查结果包含所有条目及其稳定的零起始索引、准确名称、类别、可烧录状态、存储、
包内地址、解析目标、数据大小和声明分配量。总容量明确显示 UNKNOWN；解析目标
描述当前软件规则，不保证硬件映射正确。

按准确名称、索引或两者的并集选择条目，将其数据保存为文件：

```sh
ectool extract firmware.hbinpkg --entry ap_application --output app.bin
ectool extract firmware.hbinpkg --entry ap_application,ap_updater --entry-index 0
ectool extract firmware.hbinpkg --all-entries
```

任何条目都可以提取，包括元数据和不受支持的类别。提取前会校验整个固件包；
重名条目必须使用 `--entry-index` 或 `--all-entries`（`-a`）。该命令不需要连接设备。

`--output` 只能用于单个条目。省略时，文件以条目名称命名并保存在当前目录：
BL/AP/CP/PKGFLX 固件以 `.bin` 结尾，其他条目不添加后缀。文件名中的无效字符替换为
`_`，空白名称改用条目索引；所提取条目的文件名冲突时（忽略大小写），所有冲突条目
都会追加 `_索引`。只要有任一输出文件已存在，命令就会失败且不写入任何文件；使用
`--overwrite` 可替换已有文件。固件包本身不会被覆盖。

`--entry` 和 `--entry-index` 在此命令和 `flash` 中可简写为 `-e` 和 `-x`；
`flash --interactive` 可简写为 `-i`；
`--agentboot` 在所有需要它的命令中可简写为 `-g`。

```sh
# 默认按包内顺序烧录所有受支持的 BL/AP/CP/PKGFLX 固件
ectool flash firmware.hbinpkg --agentboot /path/to/agentboot_usb.bin

# 按准确且区分大小写的名称选择；可重复选项或使用逗号列表
ectool flash firmware.hbinpkg --entry ap_application,ap_updater \
  --agentboot /path/to/agentboot_usb.bin

# 重名条目用检查结果中的索引消歧；名称和索引可以取并集
ectool flash firmware.hbinpkg --entry-index 3,4 \
  --agentboot /path/to/agentboot_usb.bin

# 类别模式与名称/索引模式互斥
ectool flash firmware.hbinpkg --class bl,ap,cp \
  --agentboot /path/to/agentboot_usb.bin

# 交互复选框：默认勾选所有受支持的固件，审核计划后确认
ectool flash firmware.hbinpkg --interactive \
  --agentboot /path/to/agentboot_usb.bin
```

PKGFLX 是通用 EigenComm FlexFile 类别。嵌入的 JSON/INI 和已知配置条目属于
元数据，不能选择烧录。不受支持的可加载条目会被明确报告；默认选择将因此失败，
可以显式选择受支持条目来排除它们。选择结果保持包内顺序，完整计划会在访问设备
前检查数据大小、声明分配量、目标溢出和写入范围重叠，但这不能验证真实容量。

`--interactive` 不能与名称、索引或类别过滤组合，需要输入、输出和显示都连接
终端。元数据不进入复选框列表；拒绝确认、取消或全部取消勾选，都会在打开端口前
停止。非交互烧录显示计划后直接执行。

现有 `flash --at-port PORT` 仅发送下载模式命令：
USB 使用 `AT+ECRST=delay,599`，UART 使用 `AT+ECRST=delay,650`。
没有通用的 `ectool at` 命令。连接多个下载设备时用 `--port` 指定。
UART 必须指定端口和匹配的 UART AgentBoot：

```sh
ectool flash firmware.binpkg --port /dev/cu.usbserial \
  --agentboot /path/to/agentboot_uart.bin
```

未指定 `--transport` 时，`17D1:0001` 端口使用 USB，其他端口使用 UART，并在日志中
显示所选方式。`--transport` 始终优先：如果操作系统没有报告原生 USB 端口的
VID/PID，请指定 `--transport usb`。在 `17D1:0001` 端口上选择 `uart` 只会给出警告，
但如果固件包启用了 dribble download，USB AgentBoot 可能写入错误数据。

AgentBoot 波特率依次采用 `--agent-baud`、包内匹配传输方式的
`_usb.baseini`/`_uart.baseini` 中的 `agbaud`、默认 `921600`。
可选控制项缺失时保留 `pullup_qspi=1` 并禁用 dribble download。
不会读取外部板级配置。运行时设备选择和端口准备由调用者负责。

UART 外层数据块长度遵循镜像头中编码的 dribble 位。禁用 dribble 时，
未对齐地址仍使用完整的 64 KiB 块；启用 dribble 时，不小于 64 KiB 的镜像
首块在下一个边界处结束。更小的镜像使用单个块。镜像写入失败可能使 flash
处于已擦除或部分写入状态，即使内层传输已被确认；镜像写入错误不会自动复位设备。

## 底层操作

独立镜像写入和擦除必须显式传入 `--unsafe`。这不表示允许覆盖主机上的输出文件。
底层操作会显示地址提示。以下地址为内存映射上的示例。

```sh
ectool flash-image image.bin --unsafe --image-type flex-file \
  --storage ap-flash --address 0x00A58000 \
  --agentboot /path/to/agentboot_usb.bin

ectool erase --unsafe --address 0x00800000 --size 0x1000 \
  --agentboot /path/to/agentboot_usb.bin

ectool dump --address 0x00800000 --size 0x1000 --output dump.bin \
  --agentboot /path/to/agentboot_usb.bin
```

镜像类型为 `bootloader`、`ap`、`cp`、`flex-file`。独立镜像的 `ap-flash`/
`cp-flash` 存储选择保留已有线上标识符和 CP 存储标记行为。dump 通过 AgentBoot
读取内存映射（Flash、RAM），已有输出文件会被拒绝。擦除范围必须 4 KiB 对齐，
每条命令最多擦除一个 64 KiB 块。没有 `unsafe` 子命令空间、`--yes` 或
`--dry-run` 参数。

命令成功后会复位设备。AgentBoot 启动后，诊断操作失败会尝试恢复复位并保留原始
错误。

## 交互式 shell

`ectool shell` 只加载一次 AgentBoot，然后在提示符下执行命令。每行语法与对应的
单次命令相同，只是不带端口和 AgentBoot 参数。即使被替换的固件正是负责进入
下载模式的那一个，也可以完成擦除、重写和校验。

```sh
ectool shell --agentboot /path/to/agentboot_usb.bin
ectool> dump --address 0x00A58000 --size 0xC8000 -o app.bin
ectool> erase --unsafe --address 0x00A58000 --size 0xC8000
ectool> flash-image app.bin --unsafe --image-type ap --storage ap-flash --address 0x00A58000
ectool> exit
```

每行可用 `flash`、`flash-image`、`erase`、`dump`、`inspect`、`extract`、`help` 和 `exit`。
底层写入和擦除仍需 `--unsafe`。命令失败时会报告错误并回到提示符，AgentBoot 保持
运行；若 AgentBoot 不再响应，shell 会提示并退出。在提示符下输入 `exit`、按
Ctrl-D 或 Ctrl-C 会退出 AgentBoot 并启动正常固件。

命令也可来自 `--script FILE` 或管道输入，每行一条（`#` 开头为注释）。此时遇到
第一个失败就停止，启动正常固件并以错误退出。

## UniLog

UniLog 保持单一命令。渲染后的记录输出到 stdout，`--out-file` 将二进制流保存到
新文件，只有显式 `--append` 才会追加。

```sh
ectool unilog --port /dev/cu.module-unilog --comdb /path/to/comdb.txt \
  --out-file capture.bin

ectool unilog --decode capture.bin --comdb /path/to/comdb.txt
```

实时采集必须显式指定串口 `--port`；离线 `--decode FILE` 与实时端口、波特率、二进制输出、
追加和实时版本检查选项互斥。不解码时用 `--raw` 替代 `--comdb`。
实时解码使用 `--comdb-version-check default|strict|off` 策略：默认探测，
版本不可用或不匹配时警告并继续；strict 停止，off 跳过探测。
实时默认波特率为 `3000000`，物理 UART 必须匹配固件；USB CDC 忽略主机侧线速，
需要时可以用 `--baud` 覆盖。

## 包验证与 Rust 库

解析器识别受支持的 fcelf `111`/`bpkg` SHA256 头，包括 52 字节基础布局及已知
`pkgmode=1` 属性。它验证计数、记录偏移、边界、字符串和每个载荷的哈希，包括
未选择的元数据以及不保留数据的解析。未知头、扩展和所有尾部残留/填充都会被拒绝，
不再将未知格式默认为旧格式。这可能拒绝尚未验证的包变体。哈希用于检查数据损坏，
不提供固件来源认证或芯片兼容性保证。

crate 根 API 保留由调用者选定的串口，以及 DLBOOT/AgentBoot 同步、传输、
内存读取、擦除和显式/恢复复位。`FlashSession::start` 及其同步行为未修改。
命令行工具可以通过 `ectool::commands`（`cli` 特性）复用 `inspect`、`extract`、`flash`、`flash-image`、
`erase`、`dump` 和 `shell` 命令：参数、检查和输出与 ectool 一致，由调用方提供打开传输并启动
`FlashSession` 的函数。

使用自有包格式的工具可以改用 `extract_with`、`Job::flash_with` 和 `shell_with`，传入
自己的加载函数（`Fn(&Path) -> Result<BinpkgResult>`，须保留条目数据），代替严格的
`load_package`。在 shell 中，每条 `inspect`、`extract` 和 `flash` 命令都用它读取包：

```rust,ignore
shell_with("tool>", script, |path| my_format::load(path), || start_session())?;
```

选择、规划以及大小/重叠检查都针对加载函数返回的结果执行，用户指定的原文件仍然不会被
覆盖。只有 `load_package` 会检查载荷哈希，因此加载函数须自行验证其格式。

仅需烧录核心时设置 `default-features = false`。包 API 新增类别判断和准确名称/
索引选择，`PackageSelection` 新增 `pkgflx` 字段。设备特定的运行时描述符、
端口适配器和产品配置属于上层调用者，不包含在通用串口烧录和日志核心中。

## 从旧版本升级

| 旧命令 | 新命令 |
| --- | --- |
| `flash PACKAGE --only bl,ap,cp` | `flash PACKAGE --class bl,ap,cp` |
| 默认只烧录 BL/AP/CP | 默认按包内顺序烧录所有受支持的 BL/AP/CP/PKGFLX |
| 无精确/索引选择 | `--entry NAME` 和/或从 0 开始的 `--entry-index INDEX` |
| `read --address ... --output FILE` | `dump --address ... --output FILE` |
| `erase --address ...` | `erase --unsafe --address ...`（4 KiB 对齐） |
| 仅库提供独立镜像传输 | `flash-image FILE --unsafe --image-type TYPE --storage STORAGE --address ADDRESS` |
| `--wait SECONDS` | `--timeout SECONDS` |
| `unilog --file FILE` / `-f FILE` | `unilog --decode FILE` |
| `unilog --out FILE` | `unilog --out-file FILE` / `-o FILE` |
| `unilog --version-check` | `--comdb-version-check default`、`strict` 或 `off` |

`--only` 已移除且没有别名。默认烧录现在包含 PKGFLX，可能增加写入；使用
`--class bl,ap,cp` 恢复旧的选择。地址不再转换：旧版本会从包地址减去
`0x800000`、给擦除地址加上它，并把部分 BL/CP 地址置零，现在所有地址都按原值
使用。`parse_binpkg` 会拒绝格式错误或不受支持的包，而不是返回部分结果；
`PackageSelection` 新增必填字段 `pkgflx`。

## 开发

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
cargo test --doc
cargo check --lib --no-default-features
cargo check --lib --no-default-features --features unilog
```

测试使用协议模拟和虚拟传输，无需硬件。
