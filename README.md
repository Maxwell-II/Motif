# Motif

**简体中文** | [English](README.en.md)

> 想法冒出来,一个快捷键记下;回头交给 agent,它直接能读。

Motif 是一个能和 AI agent 配合的备忘录。你负责随手记,agent 负责读取和执行:每条记录都是本地的一个 Markdown 文件,没有数据库、不用账号,Claude Code、Codex 这类 agent 直接读文件夹就能看到你的待办和想法,不用复制粘贴,也不用接 API。

## 💡 为什么做它

用 Notion 或手机备忘录记一个突然冒出来的想法,麻烦往往不在写,而在写之前:打开 App,想它该放哪个分区,翻到那个位置,再新建一页。等这些做完,想法可能已经没了。

反过来,图省事随手丢在一个地方,时间久了就是一大堆,没有标签,想找某一条只能从头翻。

Motif 把这两头都简化了:

- **记的时候什么都不用想**:按快捷键弹出一个输入框,写完保存,窗口消失。不用选位置,也不用填任何别的东西。
- **找的时候不乱**:有空再给想法打上自己的标签、标个优先级;之后点标签或搜关键词就能找到。

它不打算替代 Notion 或备忘录,长文档、项目资料还是放在那里。Motif 只负责接住那些来不及整理的零碎想法。

比如,你可以告诉 agent:「做 Motif 里小红书调研那条」。

## ✏️ 怎么用

1. **记**:任何时候按 `Ctrl/Cmd + Shift + Space`(可在设置里改),输入,`Ctrl/Cmd + Enter` 保存。写一半切走也没关系,草稿会保留。
   - 以 `w ` 开头(如 `w discipline`)记为**单词**,不进收件箱,单独放在侧栏「单词」里;记错了可以在条目上点「→ 单词 / → 普通条目」切换。
2. **理**:新想法先进「收件箱」。有空时打开主窗口,给它们打上标签,需要的话标个优先级。
3. **找**:点侧栏的标签筛选,或直接搜索内容。概览页会把重要的和很久没动过的事项放在最前面。

另外:数据是本地的 Markdown 文件,没有账号;支持深浅色主题、中英文界面,Windows 和 macOS 都能用。本地语音输入需先在「设置 → 本地语音」联网下载引擎和模型,之后可用输入框里的麦克风按钮或 `Alt+V` 录音和转写。

## 🗃️ 数据与同步:文件即真相

Motif **不用数据库**。每条想法就是一个人类可读的 Markdown 文件(带极简 frontmatter),存在你指定的「数据目录」里:

```
<数据目录>/
  items/<uuid>.md      # 进行中(收件箱 / 待办),一条一个文件,正文即 Markdown
  items/words/         # 单词
  items/archive/       # 已完成 / 已归档
  items/trash/         # 已删除(软删记录,所有设备同步过后可手动清空)
  tags/<uuid>.md       # 一个标签一个文件
  conflicts/           # 同步冲突中落败的文件(自动生成)
```

同步交给你**已有的同步工具**(iCloud Drive / OneDrive / Dropbox / Syncthing / git……),把数据目录放进任意一个被同步的文件夹即可。Motif 自己没有服务器、没有账号;本地语音的引擎和模型需要联网下载。

- **启动或窗口获得焦点时**重新读取目录,拾取其他设备的改动。
- **冲突处理**:同一条想法两边都改了,保留 `updated_at` 较新的一份,另一份移到 `conflicts/`,不会丢。
- 所有 `.md` 文件都能用普通文本编辑器打开,手动修改后 Motif 能正确读取。
- 文件在哪个子目录由它的字段决定(删除 → `trash/`、单词 → `words/`、完成/归档 → `archive/`),标完成、删除时自动挪过去;放错的会在下次打开时自动归位。

### 🤖 给 agent 用

数据目录就是纯文本,可以让 AI agent 直接读取、编辑和移动你的记录。下面这段可以直接贴给 agent,路径换成它那边的:

> 我的 Motif 数据在 `<数据目录>/items/`,每条一个 `.md`:开头 `---` 之间是 frontmatter,后面是正文(我的原话)。文件按状态自动分在几个目录里:
>
> - **`items/*.md`(只看这一层)= 进行中**:
>   - `status: todo`:我确认过的待办;
>   - `status: inbox`:还没整理的随手记,里面混着待办、想法、方案草稿、贴进来的消息,**请按正文判断是不是待办**;设了 `priority` 的基本都是待办。
> - **`items/words/` = 单词**:正文第一行通常是词,后面可能跟中文说明。
> - **`items/archive/` = 做完了**(`status: done`)或不再关心(`status: archived`);`updated_at` 可以近似当作完成时间(之后编辑过也会刷新)。
> - **`items/trash/` = 已删除,忽略。**
> - `priority`:1 最高,`null` = 没设。`tags` 是标签 id,名字在 `<数据目录>/tags/<id>.md` 的 `name`。
> - 以文件里的字段为准:偶尔有文件还没挪到对应目录(Motif 下次打开时会自动归位),或同一个 `id` 出现两份(同步冲突副本,取 `updated_at` 新的)。
> - 修改正文或字段时保留其他 frontmatter,并把 `updated_at` 更新为当前 ISO 8601 时间。普通条目完成时设 `status: done`,归档时设 `status: archived`,将文件移到 `items/archive/`。
> - 删除时设 `deleted_at` 和 `updated_at` 为当前 ISO 8601 时间,移到 `items/trash/`,保留文件作为软删除记录。目录优先级是:已删除 → `trash/`;否则 `kind: word` → `words/`;否则完成或归档 → `archive/`;其余 → `items/`。

## 🚀 安装

到 [Releases](../../releases) 下载对应平台的安装包:

- **Windows**:`Motif_x.y.z_x64-setup.exe`
- **macOS**(Intel / Apple 芯片通用):`Motif_x.y.z_universal.dmg`

Windows 安装包未签名;macOS 应用使用 ad-hoc 签名,没有 Developer ID 签名和公证。首次打开可能被系统拦截:

- **Windows**:SmartScreen 提示时点「更多信息」→「仍要运行」。
- **macOS**:先双击打开一次(会被拦截),再到「系统设置 → 隐私与安全性」,在底部点「仍要打开」。若提示「已损坏,无法打开」,在终端执行 `xattr -cr /Applications/Motif.app` 后再打开。

升级时直接覆盖安装,数据不受影响。

## 🛠️ 从源码构建

依赖:[Node.js](https://nodejs.org/) 20.19+ 或 22.12+、[Rust](https://www.rust-lang.org/) 稳定版,以及 [Tauri 2 的系统依赖](https://tauri.app/start/prerequisites/)。

```bash
npm install          # 安装前端依赖
npm run tauri dev    # 开发模式(热重载)
npm run tauri build  # 打包当前平台安装包
```

产物在 `src-tauri/target/release/bundle/` 下。

## 🧱 技术栈

| 层 | 选型 |
|---|---|
| 桌面框架 | Tauri 2 |
| 前端 | Vite + React 19 + TypeScript |
| 样式 | Tailwind CSS v4 |
| 状态管理 | Zustand |
| 存储 | 本地 Markdown 文件(无数据库) |

## 📄 许可证

[MIT](LICENSE) © 2026 Maxwell
