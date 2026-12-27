# 文档贡献指南

[返回项目文档](README.md)

## 文档约定

每篇工程设计与实现文档在文件开头的 YAML frontmatter 中记录 `doc_status`、`doc_owner` 和 `status_reviewed`。负责方用项目或模块名。日期表示最近一次核对文档归类和适用范围的时间，验收结果另行记录。

| 状态 | 适用范围 |
| --- | --- |
| `canonical` | 阅读入口或现行规范。索引的状态不传递给其中的提案 |
| `proposal` | 待验证的设计、接口和计划 |
| `implemented` | 有代码、版本范围及可复核测试的实现记录 |
| `operations` | 在指定环境验证过的操作手册 |
| `reference` | 调研及背景材料 |
| `deprecated` | 已决定放弃的方案及理由 |

实现一部分就将相应行为移入主题文档，在 `implementation/` 记录提交、测试环境、结果和限制。剩余设计留在提案里。编号不复用，索引保留去向。若改变接口，同一次 PR 更新引用它的示例和用例。

提交前运行 `scripts/check-docs.py`，CI 也会运行：核对 `proposals/` 和 `implementation/` 每篇开头的三项信息，全部文档里指向仓库内文件和标题的链接，以及[验收用例与测试的对应表](implementation/acceptance.md)没有遗漏。外部网址不检查。

公开材料只用合成数据。禁止粘贴真实终端会话、私有仓库路径、用户标识、密钥、设备唯一标识或未经脱敏的崩溃记录。
