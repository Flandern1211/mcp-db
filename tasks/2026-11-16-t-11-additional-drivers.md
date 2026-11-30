# T-11 扩展 MySQL/MariaDB、SQLite 与 SQL Server

| 项目 | 内容 |
| --- | --- |
| 档位 | 完整：新增驱动、方言解析与真实权限边界 |
| 状态 | 进行中 |
| 依赖 | T-10 |
| AC | AC2-02、AC2-08、AC2-11 及对应工具的增量驱动范围 |
| 基线 | `57041e4` |
| 任务分支 | `feat/zcode/t-11-additional-drivers` |
| 合并目标 | `develop` |
| worktree | 未分配 |
| 集成分支提交 | — |

## 1. 范围

- 按 PRD 后续阶段扩展 MySQL/MariaDB、SQLite、SQL Server 的普通数据库能力。
- 每个驱动实现连接、元数据、方言 SQL 分类、profile 路由和资源限制。
- 每个驱动用 query profile 绕过 MCP 分类直测 INSERT/UPDATE/DELETE 和 schema DDL，证明数据库或文件边界拒绝且夹具不变。
- 评估并实现对应建库能力；未支持驱动或语句明确拒绝，不退回通用 SQL。
- 更新 PRD、SPEC 支持矩阵和发布门禁。
- 不改变首版 PostgreSQL 的已完成契约。

## 2. 验收例子

1. 每个新驱动在未完成负向边界验证前不能启用查询路径或被标为已支持。
2. 每个驱动通过独立真实集成矩阵：DML/DDL 被拒绝、夹具不变、正常查询仍成功。
3. 方言不支持的语句在外部执行前拒绝；工具和 source 发现只展示实际可用驱动。
4. 若实现建库，grant、provision 隔离、配额、审批和未知结果语义与 PostgreSQL 一致。

## 3. 计划与风险

- Bug 根因检查：不适用。
- 设计依据：PRD 4.2、SPEC 3.2/3.4/3.5 与首版实现契约。
- 步骤：逐驱动 spike → 连接/元数据 → 方言策略 → 只读负向集成 → 资源限制 → 可选建库 → 发布门禁。
- 拆分结论：每个驱动都有独立真实边界和失败风险；可按驱动再拆提交或子任务，但不能在验证前宣称支持。
- 并行判定：各驱动可使用独立环境；共享 tool/路由契约的变更串行合入。
- 风险：方言 parser 覆盖不足或驱动能力差异；采用 fail-closed 和逐驱动白名单。
- 第一性原理检查：新增驱动不能降低原有授权、审批和只读边界。
- 对抗性审查：覆盖 SQLite 文件只读、MySQL/MariaDB 方言差异和 SQL Server `EXEC`/`MERGE` 等间接或特殊语法。
- 奥卡姆检查：不为一两个驱动新增通用抽象；先复用已验证的 profile/route/approval 路径。

## 4. 测试与证据

| 层级 | AC | 命令或步骤 | 环境 | 结果 | 🔴 未验证 |
| --- | --- | --- | --- | --- | --- |
| 单元/真实集成 | 增量 AC2 范围 | 各驱动 parser 矩阵与只读负向入口 | 临时 SQLite + 受控 MySQL/MariaDB/SQL Server | 未开始 | 全部 |

外部写调用数：逐驱动记录。证据位置：本任务文件与受控集成记录。

### 4.1 2026-11-18 SQLite 增量证据

| 层级 | AC | 命令或步骤 | 环境 | 结果 | 未验证 |
| --- | --- | --- | --- | --- | --- |
| 真实文件边界 | AC2-02、AC2-08、AC2-11 | `cargo test --locked -j 1 --test sqlite_driver`：临时 SQLite 文件，query profile 正常 SELECT；同一连接直接 INSERT/UPDATE/DELETE/CREATE/DROP/ALTER/CREATE INDEX 全部被 SQLite 以只读/权限错误拒绝，行与 schema 快照不变；mutate/schema profile 可写 | Docker `rust:1.89-slim-bookworm`，本地临时文件 | 8 passed, 0 failed, 0 ignored | MySQL/MariaDB、SQL Server |
| 方言策略 | AC2-15 | 同一测试：多语句、ATTACH/DETACH、PRAGMA、VACUUM、REINDEX、ANALYZE、load_extension、触发器、虚拟表、TRUNCATE、CREATE DATABASE、原始 EXPLAIN 全部在外部执行前拒绝；query/mutate/DDL 分类保持分离 | 同上 | 通过 | 其他驱动方言 |
| 资源限制 | AC2-08 | 同一测试：max_rows 截断为 rowCount=2/returnedRows=1/truncated=true；50ms 超时的递归 CTE 返回 ResourceLimit，随后同一 profile 查询成功 | 同上 | 通过 | — |
| 元数据/explain | AC2-02 | 同一测试：`sqlite_master` 列出表/视图且排除 `sqlite_*`，schema 统一 `main`；`pragma_table_info`、`pragma_index_list`、`pragma_foreign_key_list` 输出与 PostgreSQL provider 同形；explain 生成 `EXPLAIN QUERY PLAN` | 同上 | 通过 | — |
| 状态迁移 | AC2-11、AC2-22 | `cargo test --locked --lib state::store::migration_tests`：v4 状态带 source/profile/grant/approval/audit 行升级到 v5，旧行保留，`PRAGMA foreign_key_check` 无违规；sqlite source 可写入并在重启后保持；`Driver::parse("mysql"/"mssql")` 仍拒绝 | 临时状态库 | 通过 | — |
| 全量回归 | 既有 AC | `cargo fmt && cargo test --locked -j 1 && cargo clippy --locked -j 1 --all-targets --all-features -- -D warnings`（另验证 `cargo fmt --check`） | Docker `rust:1.89-slim-bookworm` | fmt 通过；123 passed, 11 ignored, 0 failed；clippy 0 warnings | 11 个 ignored 为需显式 `MCPDB_TEST_PG_*` 的真实 PostgreSQL 集成用例 |

只读边界证据：query profile 以 `SQLITE_OPEN_READ_ONLY` 打开并设置 `PRAGMA query_only=ON`；连接交给工具前读取 `PRAGMA query_only` 必须为 1，并对已有表执行 `DELETE ... WHERE 0`、对 main schema 执行 `CREATE TABLE` 探针，只有 SQLite 返回只读/权限错误才放行。测试同时用独立只读连接直接尝试 DML/DDL，确认失败类型与夹具不变。

本增量只新增 SQLite；MySQL/MariaDB、SQL Server 未实现。

### 4.2 2026-11-30 MySQL/MariaDB 增量证据

| 层级 | AC | 命令或步骤 | 环境 | 结果 | 未验证 |
| --- | --- | --- | --- | --- | --- |
| 真实 MySQL 边界 | AC2-02、AC2-08、AC2-11 | `MCPDB_TEST_TIMEOUT=1200 bash scripts/mysqltest.sh`：脚本启动一次性 MySQL，创建 `mcpdb_rw`（库内全权限）与 `mcpdb_ro`（仅 SELECT）账号、2 行只读夹具，再运行 `tests/mysql_driver.rs` | Docker Desktop；`mysql:8.4`（服务端 8.4.13）临时容器 + 私有 Docker 网络；`rust:1.89-slim-bookworm`；运行结束删除容器与网络 | 4 passed, 0 failed, 0 ignored（1.16s） | SQL Server |
| MariaDB 兼容性 | AC2-02、AC2-08、AC2-11 | `MCPDB_MYSQLTEST_IMAGE=mariadb:11.4 MCPDB_TEST_TIMEOUT=1200 bash scripts/mysqltest.sh` | 本机无 `mariadb` 镜像；Docker Hub `registry-1.docker.io:443` 连接超时，镜像拉取失败 | 未运行（环境阻塞） | MariaDB 真实实例 |
| query profile 只读边界 | AC2-02、AC2-11 | 同一测试：用读写账号作为 query profile，先正常 SELECT 2 行；再直接执行 INSERT/UPDATE/DELETE/DROP/ALTER/CREATE，全部返回 `InvalidInput`；每次后比对夹具行与探针表列数不变；随后 SELECT 恢复 | 同上 | 通过 | — |
| 只读账号边界 | AC2-02、AC2-11 | 同一测试：`mcpdb_ro` 独立连接直接执行同一组六条语句，全部被服务端以 1044/1142/1143/1227/1290/1792 拒绝，夹具不变 | 同上 | 通过 | — |
| 写入/元数据/explain/限制 | AC2-02、AC2-08 | 同一测试：mutate profile 执行 INSERT/UPDATE/DELETE，`rowCount` 均为 1；`list_tables` 返回 parent/child 且 kind=BASE TABLE；`describe_table` 返回 3 列、主键、索引与外键；`EXPLAIN FORMAT=JSON` 含 `query_block`；`max_rows=2` 时 `rowCount=3`、`returnedRows=2`、`truncated=true`；连接测试返回 `mcpdb_test`/`mcpdb_rw`/8.x | 同上 | 通过 | — |
| 语句超时 | AC2-08 | 同一测试：100ms 超时的 `SELECT SLEEP(2)` 返回 `ResourceLimit`，随后同一 profile 查询成功 | 同上 | 通过 | — |
| 方言策略 | AC2-15 | `cargo test --locked --test sql_policy`：MySQL 方言拒绝 `CREATE/DROP DATABASE`、`CREATE/DROP SCHEMA`、`USE`、`SET`、`CALL`、`GRANT/REVOKE`、`CREATE/ALTER USER`、触发器/存储过程/事件、`LOAD DATA`、`RENAME TABLE`、`INTO OUTFILE/DUMPFILE`、`FOR UPDATE`、`LOCK IN SHARE MODE` 与多语句；query/mutate/DDL 分类保持分离；explain 生成 `EXPLAIN FORMAT=JSON` | Docker `rust:1.89-slim-bookworm` | 11 passed, 0 failed | — |
| 状态迁移 | AC2-11、AC2-22 | `cargo test --locked --lib state::store::migration_tests`：v6 状态升级到 v7，旧行保留，`sources` 的 driver CHECK 接受 `mysql`，`PRAGMA foreign_key_check` 无违规；`tests/state.rs` 断言 v7 且 MySQL source 不接受 `create_database` grant | 临时状态库 | 通过 | — |
| 全量回归 | 既有 AC | `MCPDB_STEP_TIMEOUT=1800s MCPDB_GROUP_TIMEOUT=3600s bash scripts/verify.sh fast` | Docker `rust:1.89-slim-bookworm` | fmt 通过；clippy 0 warnings；167 passed, 15 ignored, 0 failed（562s） | 15 个 ignored 为需显式 MySQL/PostgreSQL 夹具的真实集成用例 |

MySQL 只读边界证据：query profile 每次新建连接后执行 `SET SESSION TRANSACTION READ ONLY`，读取 `@@session.transaction_read_only` 必须为 1（MariaDB 在 1193 时回退 `@@session.tx_read_only`）；随后在 `START TRANSACTION READ ONLY` 内对现有基表执行 `DELETE ... WHERE 0`、对默认数据库执行随机名 `CREATE TABLE` 探针，只有服务端返回只读/权限错误才放行；实际查询与 explain 也各自在显式只读事务内运行。真实集成测试同时用独立只读账号直接尝试同一组 DML/DDL，证明账号边界与夹具不变。MySQL 不提供 `create_database`，审批前与执行路径均明确失败；本增量不启用数据库 TLS。

## 5. 交付

- 提交与 `TASK.md`：SQLite 增量 `6aa69f6`，合入 `bfc1b38`；MySQL/MariaDB 增量提交 `3158c9e`，任务分支 `feat/zcode/t-11-additional-drivers`，未推送/未合并。T-11 保持进行中：SQL Server 未实现，MariaDB 尚未单独验证。
- 独立复跑：`MCPDB_STEP_TIMEOUT=1800s MCPDB_GROUP_TIMEOUT=3600s bash scripts/verify.sh fast` → fmt 通过、clippy 0 warnings、167 passed / 15 ignored / 0 failed（562s）；`MCPDB_TEST_TIMEOUT=1200 bash scripts/mysqltest.sh` → 4 passed / 0 failed / 0 ignored。CLI 帮助补充 `mysql` 后，`cargo test --locked --bin mcp-db` → 5 passed。MariaDB 运行因 Docker Hub 镜像拉取超时未执行。
- 外部写调用数：真实集成只写入一次性 Docker 容器内的测试库；未触碰用户本机 MySQL 84 服务或其他外部数据。已接受风险：无。
- 用户验收：未执行。真实 MySQL 证据由实现者执行；按 AGENTS 9.12 需用户或独立会话复跑确认。

| 类型 | 项目 | 原因 | 影响 | 开发可以做什么 | 阻塞后续 |
| --- | --- | --- | --- | --- | --- |
| 🔴 未测试 | SQL Server 增量 | 未实现；状态层与执行层明确拒绝 | 影响 T-11 的 SQL Server 范围；用户不能使用 SQL Server source；不处理则 T-11 无法覆盖原计划全部驱动 | 实现 SQL Server 连接、方言与只读负向矩阵；关闭条件：真实实例 DML/DDL 拒绝、夹具不变、查询恢复 | 否 |
| 🔴 未测试 | MariaDB 真实实例 | 本机无镜像；`docker pull mariadb:11.4` 因 `registry-1.docker.io:443` 连接超时失败；MySQL 8.4 已 4 passed | 影响 MariaDB 兼容性声明；用户使用 MariaDB 时只有共用适配器推断；不处理则不能宣称 MariaDB 已验证 | 网络恢复后运行 `MCPDB_MYSQLTEST_IMAGE=mariadb:11.4 MCPDB_TEST_TIMEOUT=1200 bash scripts/mysqltest.sh`；关闭条件：4 passed | 否 |
| 🔴 未验收 | MySQL 真实只读边界 | 由实现者执行，尚无第二方复跑 | 影响 AC2-02/AC2-08/AC2-11 的用户可见验收；不处理则任务最高保持待验收 | 由用户或未参与实现的会话复跑 `scripts/mysqltest.sh` 并确认 | 否 |
| 🔴 未验收 | 管理页建源驱动选择 | Web 建源仍固定 PostgreSQL；CLI 与管理 API 已支持 `mysql` | 影响管理页直接创建 MySQL source 的体验；不处理则用户须先用 CLI 建源 | 增加驱动下拉并补前端回归；或明确接受 CLI 路径 | 否 |
