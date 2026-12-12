# rustdesk-server-geo — hbbs 中继自动择优

在 [lejianwen/rustdesk-server](https://github.com/lejianwen/rustdesk-server) v0.1.2（rustdesk-server 1.1.14 系，即 `lejianwen/rustdesk-server-s6` 镜像内的同源代码）基础上，为 hbbs 增加**按会话双方 IP 归属地自动选择中继**的能力。

> 客户端零配置：不需要在客户端手动指定中继服务器。每次连接请求到达 hbbs 时，按下方规则实时决定这场会话用哪台中继。

## 与上游的差异

| 项 | 上游 (v0.1.2 / 1.1.14) | 本 fork |
|---|---|---|
| 多中继选择 | 每 3 秒探活，**轮询**所有存活 relay（`get_relay_server` 忽略会话双方 IP） | 新模块 `relay_geo`：按会话双方 IP 归属地区域决策 |
| 跨境会话 | 轮询随机分配（CN↔境外会话可能落到 CN↔境外民用直连路径） | CN↔INTL 跨区会话**固定走 INTL 侧 relay**（跨境段改为 CN→INTL 骨干路径） |
| 可观测性 | 无选择日志 | 每次决策打 `relay-select:` 日志行 |
| 兼容性 | — | `RELAY_SELECT_MODE` 缺省为 `rotation`，即上游原行为；配置缺失/非法自动回退轮询 |
| 版本串 | `1.1.14` | `1.1.14-geo`（`hbbs --version` 可区分） |

其余行为（密钥、端口、ENCRYPTED_ONLY、探活剔除、s6 部署方式）与上游完全一致。

## 选择规则（geo 模式）

```
连接请求 (pa, pb)
  ① IP→区域归类：最长前缀匹配
     - RELAY_GEO_CIDRS_FILE（chnroute 风格文件，每行一个 CIDR，# 注释）
     - RELAY_GEO_CIDRS（内联，与文件合并）
     - 不匹配任何 CIDR 的 IP → 按 RELAY_GEO_DEFAULT 归类
  ② 组合决策
     - 同区 pa/pb      → 该区的 relay
     - 跨区（默认 CN↔INTL）→ RELAY_GEO_CROSS 指定区域的 relay（默认 INTL）
     - 目标 relay 不在存活列表 → 回退轮询（仅存活 relay）
  ③ 日志：relay-select: pa=<ip>(CN) pb=<ip>(INTL) -> relay-global.example.com:21117
```

设计说明：**不做 hbbs→relay 的延迟实测来择优**——hbbs 位于其中一台服务器上，测到的同机 relay 延迟恒为 0，必然偏向；按归属地推断是 RustDesk Pro 同款思路，且对本项目目标场景（CN 与境外设备互访）结论稳定。

## 配置项（hbbs 环境变量）

| 变量 | 默认 | 说明 |
|---|---|---|
| `RELAY_SELECT_MODE` | `rotation` | `geo` 启用择优；`rotation` 为上游轮询 |
| `RELAY_GEO_RELAYS` | 空 | `host:port=区域,...`，每个 relay 的区域标签 |
| `RELAY_GEO_CIDRS` | 空 | `区域=CIDR,...` 内联网段，与文件合并；`0.0.0.0/0` 可作兜底区域 |
| `RELAY_GEO_CIDRS_FILE` | 空 | chnroute 风格文件路径（每行一个 CIDR，`#` 注释；坏行跳过并计数） |
| `RELAY_GEO_CROSS` | `INTL` | 跨区会话使用的目标区域 |

## 部署

### 1. 构建镜像

二进制必须静态链接（运行底座是 Alpine 系 s6 镜像）。两种方式：

**A. 主机上 cargo 构建 + 覆盖二进制**（本项目实际使用的方式）：

```bash
# 在内存充足的 Linux 主机上（~1-2GB 编译开销）
git clone https://github.com/yu-fu01/rustdesk-server-geo.git
cd rustdesk-server-geo
cargo build --release --all-features
# 用 `file target/release/hbbs` 确认 static-pie / musl；非静态请改用 musl target
```

`Dockerfile.geo`（仓库内）演示把二进制装回 s6 镜像：

```bash
docker build -t rustdesk-server-geo:1.1.14-geo -f Dockerfile.geo .
```

**B. 直接拉发布镜像**（省去构建）：

```bash
docker pull freeisl/rustdesk-server-geo:1.1.14-geo
```

### 2. 两台中继的 compose 示例

假设：`relay-cn.example.com` 部署在大陆（CN 区），`relay-global.example.com` 部署在境外（INTL 区），hbbs 部署在大陆那台。两台都用同一对 `id_ed25519` 密钥（密钥沿用原部署即可，`docker compose down/up` 不影响挂载的密钥）。

```yaml
services:
  rustdesk:
    image: freeisl/rustdesk-server-geo:1.1.14-geo
    container_name: rustdesk-server
    environment:
      - RELAY=relay-global.example.com:21117,relay-cn.example.com:21117
      - ENCRYPTED_ONLY=1
      - RELAY_SELECT_MODE=geo
      - RELAY_GEO_RELAYS=relay-cn.example.com:21117=CN,relay-global.example.com:21117=INTL
      - RELAY_GEO_CIDRS=INTL=0.0.0.0/0
      - RELAY_GEO_CIDRS_FILE=/data/chnroute.txt
      - RELAY_GEO_CROSS=INTL
    ports:
      - 21115:21115
      - 21116:21116
      - 21116:21116/udp
      - 21117:21117
      - 21118:21118
      - 21119:21119
    volumes:
      - ./data/hbbs:/data
      - ./chnroute.txt:/data/chnroute.txt:ro
    restart: always
```

> `RELAY`（hbbs 的广播列表）写**全部**中继：geo 模式从存活列表里按区域挑，广播列表是它的候选池。chnroute 获取：`curl -o chnroute.txt https://raw.githubusercontent.com/misakaio/chnroute2/master/chnroute.txt`（建议每月刷新）。境外那台的 compose 用同一镜像与同一套 geo env，`RELAY` 指自己的域名。

### 3. 客户端

- **中继服务器字段留空**（填了会覆盖 hbbs 的决策，等于回到手动指定）
- ID 服务器填大陆那台；通讯录/API 服务器按需
- 换镜像重启后客户端会自动重注册，无需其他操作

### 4. 验证

```bash
# 版本区分
docker exec rustdesk-server hbbs --version        # → 1.1.14-geo
# 直接调择优函数（host1 host2 顺序任意）
docker exec rustdesk-server hbbs test-geo 203.0.113.10 8.8.8.8
# 看实时决策
docker logs --since 5m rustdesk-server 2>&1 | grep relay-select
# 示例输出
# relay-select: pa=203.0.113.10(CN) pb=8.8.8.8(INTL) -> relay-global.example.com:21117
```

连接一次远端设备，日志出现 `relay-select` 行即为择优生效（打洞成功走 P2P 时中继不参与搬数据，但决策行仍会打印）。

### 5. 回滚

```yaml
- RELAY_SELECT_MODE=rotation   # 或删除全部 RELAY_GEO_* env
```
`docker compose up -d` 即回到上游轮询行为；镜像换回 `lejianwen/rustdesk-server-s6` 同样兼容（它不读取 geo env）。

## 已知边界

- 归类粒度是「国家/区域级」，不是每条路径的实时延迟实测（原因见上文设计说明）。
- `RELAY_GEO_CIDRS_FILE` 目前不自动刷新，需自行定期更新文件并重启容器（`docker compose restart` 秒级）。
- 首次进入 geo 模式时建议观察 `relay-select` 日志确认归类符合预期（`(?)` 表示该 IP 未能归类）。

## License

AGPL-3.0（继承自 rustdesk-server）。本仓库为私有部署使用，若公开分发请保持同许可并开放源码。

## 致谢

- [rustdesk/rustdesk-server](https://github.com/rustdesk/rustdesk-server)
- [lejianwen/rustdesk-server](https://github.com/lejianwen/rustdesk-server)（v0.1.2 底座）及 [lejianwen/rustdesk-api](https://github.com/lejianwen/rustdesk-api)
- [misakaio/chnroute2](https://github.com/misakaio/chnroute2)（CN 网段数据）
