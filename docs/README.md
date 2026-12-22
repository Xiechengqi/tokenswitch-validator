# 文档索引 · Documentation Index

| 文档 | 内容 | 状态 |
|---|---|---|
| [api-console.md](api-console.md) · [公开 OpenAPI](public.openapi.yaml) | 管理页调试、授权、预检和任务跟踪 | 使用手册 |
| [diagnostics.md](diagnostics.md) · [OpenAPI](diagnostics.openapi.yaml) | 私有单格测试、权限、报告、复跑与临时授权 | 运维手册 |
| [operations.md](operations.md) | 默认权限、执行成本、验证边界、备份与回退 | 运行手册 |
| [auto-discovery-design.md](auto-discovery-design.md) | 自动发现与远程执行设计：Router 连接导入、Share 卡片中心模型、机器扫描接入 CLI。M1/M2/M3 已实施 | 权威（描述现行行为） |

## 约定

- 仓库根目录只放 `README.md`（中文）和 `README_EN.md`（英文）；其余文档都在 `docs/` 下并在此登记
- `migrations/init.sql` 是合并 v7 基线。旧库按 `src/db.rs` 保留的 v1–v7 序列升级，再依次应用 `0008_evidence.sql`、`0009_identity.sql`、`0010_diagnostics.sql` 和 `0011_api_console.sql`。v11 会检查关键表、索引、视图和触发器。
- 项目早期的规划草案 PLAN.md 已移出版本控制（规划文档不入库），不再作为参考
