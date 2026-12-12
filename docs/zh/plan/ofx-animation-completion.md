# Quercus OFX 动画套件补全计划

> 关联 Issue：#9（依赖 #6）
> 更新日期：2026-12-12
> 状态：第 1–7 步已完成；PR #55 评审加固已完成。

## 1. 目标与现状

本计划用于补全普通 OFX 参数动画桥接、动态参数属性和高级轨道行为。实现复用
`NodeCore::KeyframeTrack`，不另建一套独立动画模型，也不混淆普通时间关键帧与
OFX Parametric 曲线。

#6 已提供以下基础：

- `NodeCore::KeyframeTrack` 的 Hold、Linear、Bezier 求值。
- 普通 OFX 参数到节点轨道的读取、写入、删除、复制和 Undo/Redo。
- worker 动画快照与 IPC。
- 项目 XML 的关键帧持久化。

主要后续缺口为通知与重入、动态元数据同步，以及 loop、ping-pong、relative 和独立
前后外推。

## 2. 参数能力矩阵

| 参数类型 | 时间求值 | 普通关键帧读写/复制 | Derivative/Integral |
| --- | --- | --- | --- |
| Double | 支持 | 支持 | 支持 |
| Double2D/3D | 支持 | 整值轨道、逐分量插值 | 返回 `ErrUnsupported` |
| Integer/2D/3D | 支持 | 支持，保留现有量化规则 | `ErrUnsupported` |
| RGB/RGBA | 支持 | 整值轨道、逐分量计算 | 支持所有 OFX 分量 |
| Bool/Choice | 返回静态值 | 不支持动画；动画修改返回明确错误 | `ErrUnsupported` |
| String/StrChoice | 返回静态字符串 | 仅支持静态值复制 | `ErrUnsupported` |
| Parametric | 仅走 Parametric Suite | 禁止写入普通时间轨道 | `ErrUnsupported` |

统一约束：

- `Animates=0` 的数值参数走静态路径，不允许通过 Suite 写入轨道。
- 非动画参数的 `GetNumKeys` 返回 0；非法索引、时间、句柄和不支持操作返回明确的
  OFX 状态。
- 失败时不得修改输出参数、节点值或轨道。
- worker 的动画快照只读；渲染期间的动画写入不得只修改临时实例后伪装成功。
- 普通时间关键帧与 Parametric 控制点保持独立。

## 3. 分阶段实施

### 3.1 第 1 步：能力测试和动画探针（已完成）

- 新增独立的 `org.quercus.test-plugin.animation` 测试插件，避免改变原有插件描述符。
- 覆盖 Double、Double2D/3D、Integer/2D/3D、RGB/RGBA、Bool、Choice、String 和
  Parametric。
- 通过 `animationProbe` 记录时间查询、关键帧写入、关键帧数量、导数和积分。
- 通过 `dynamicProbe` 修改 Secret、Enabled、Label、Hint、Min/Max 和 Choice 选项。
- 记录 `instanceChanged` 的参数名、reason、time、action 顺序和重入次数。
- 固化负时间、子帧、空轨道、单键轨道、非法索引、NaN/Inf 和静态参数回归语义。

主要文件：

- `crates/quercus-ofx-plugin/cbits/quercus_test_plugin.c`
- `crates/quercus-ofx-plugin/tests/animation_probe_test.rs`
- `crates/quercus-ofx-plugin/src/suites/param/tests.rs`

### 3.2 第 2 步：轨道导数、积分和 OFX 接线（已完成）

在 `KeyframeTrack` 上提供按分量计算的纯函数 API：

- `derivative_at(time, component)`。
- `integral(time1, time2, component)`。

数学语义：

- 空轨道由 OFX 层回退到静态值；单键、首键前和末键后的导数为 0。
- 静态值积分为 `value * (time2-time1)`。
- Hold 导数为 0，积分按常量段累计。
- Linear 导数为斜率，积分使用梯形面积。
- Bezier 在归一化区间中求解 `x(u) -> u`，二分迭代有固定上限；时间控制点必须单调。
  导数使用 `(dy/du)/(dx/du)`。
- Bezier 积分对 `y(u)x'(u)` 进行解析多项式积分，不使用依赖调用历史的数值采样。
- 反向积分交换区间并取负。
- 精确内部关键帧采用出段导数，末键采用入段导数。
- 可去的 `0/0` 切线使用有限极限；真正奇异、非单调时间映射、NaN/Inf 和非有限结果
  返回错误，普通取值对非法曲线确定性回退为线性。

OFX 边界：

- Double、RGB、RGBA 通过 C varargs shim 逐分量读取和写回。
- 所有结果先写入临时数组，成功后再写插件输出；失败时输出保持不变。
- Double2D/3D、Integer、Bool、Choice、String 和 Parametric 返回
  `kOfxStatErrUnsupported`。

主要文件：

- `crates/quercus-node/src/keyframe.rs`
- `crates/quercus-node/tests/value_keyframe_test.rs`
- `crates/quercus-ofx-plugin/cbits/ofx_param_shim.c`
- `crates/quercus-ofx-plugin/src/suites/param.rs`

### 3.3 第 3 步：`paramCopy` 和普通动画写入（#6 已完成）

复核现有代码后，Issue #9 对 `paramCopy` 的核心验收已经由 #6 完成：类型检查、时间
偏移、范围过滤、目标标准值与轨道整体替换，以及一次操作对应一次 Undo/Redo。因此
不需要再安排一轮重复开发。本节保留为语义说明、验收核对和后续可选加固参考。

当前 Suite 实现位于 `crates/quercus-ofx-plugin/src/suites/param.rs`，底层原子替换命令
位于 `crates/quercus-ofx-plugin/src/node.rs`。后续加固时可重点核对：

- 源参数有动画、目标不可动画时，动画被静默丢弃。
- 节点写入失败后又写实例缓存，造成“返回成功但节点没更新”。
- Undo/Redo 只恢复节点，插件缓存或 `IsAnimating` 没有同步。
- 自复制、空范围、空轨道等边界行为不一致。
- 一次复制意外产生多条撤销记录。

#### 3.3.1 复制语义

一次 `paramCopy(dst, src, offset, range)` 复制两部分：

1. 源标准值，即没有关键帧时使用的值，而不是某个随机时间点的插值结果。
2. 源动画轨道，即经过范围过滤和时间偏移后的完整轨道。

例如源参数为：

```text
标准值 = 0.25
关键帧 = [0s, 2s, 4s]
range = [1s, 3s]
offset = 10s
```

复制后目标必须变为：

```text
标准值 = 0.25
关键帧 = [12s]
```

处理顺序是先按源时间过滤得到 `2s`，再应用偏移得到 `12s`。目标原来的标准值和
所有关键帧全部被替换。标准值不参与 range 过滤，因此仍然复制 `0.25`。

统一边界规则：

- `range == null` 或 `[0,0]`：复制全部关键帧。
- `offset` 只影响关键帧时间，不影响标准值。
- 即使范围内没有关键帧，也复制源标准值并把目标轨道替换为空轨道，不能保留旧轨道。
- 自复制同样遵循替换语义。`paramCopy(p, p, 10, null)` 后只保留偏移后的轨道，
  不是把新键合并进旧轨道。

#### 3.3.2 语义参考实现顺序

现有实现可以按以下六个阶段理解和验收，不要求按此顺序重写。

**第一阶段：完整预校验**

在读取或修改目标前检查：

- `dst`、`src` 都是有效实例参数，不能是 describe 句柄。
- 两边 OFX 类型完全一致，节点输入类型兼容。
- `dstOffset` 有限，range 两端有限且 `min <= max`。
- 数值中没有非法 NaN/Inf。
- 当前上下文允许写入；worker 快照上下文应拒绝修改。

如果源轨道非空而目标 `Animates=0`，返回 `ErrUnsupported`，不能复制静态值后悄悄
扔掉动画。

**第二阶段：获取源快照**

在任何修改发生前一次性取得源标准值、源完整轨道和源值类型。自复制也必须先快照，
否则偏移后的写入可能污染后续读取。

绑定节点时以 `NodeCore` 为事实源；未绑定实例才使用本地轨道。渲染 worker 读取不可变
动画快照。

**第三阶段：构造目标新轨道**

以纯函数方式处理，不修改任何现有状态：

```text
for key in source.keys:
    如果 range 存在且 key.time 不在范围内：
        跳过

    new_key = 完整克隆 key
    new_key.time = key.time + offset
    插入 new_track
```

克隆内容包括值、Hold/Linear/Bezier 插值、Bezier 入出手柄，以及第 6 步加入的
pre/post 外推配置。时间继续集中走 OFX `f64` 秒到节点 `Rational` 的转换，避免
GetKeyTime、Copy、Delete 之间出现时间查找不一致。

**第四阶段：一次性替换目标**

底层命令保存旧标准值、旧完整轨道、新标准值和新完整轨道：

```text
Redo: standard = new_standard, track = new_track
Undo: standard = old_standard, track = old_track
```

不能只保存被复制范围内的旧关键帧，因为目标轨道是整体替换。如果目标不存在或节点
类型不兼容，直接返回错误，不能退化为只更新 `ParamInstance` 本地缓存。

**第五阶段：提交 Undo**

一次 `paramCopy` 自身只产生一条 Undo 命令：

- 不在 `paramEditBegin/End` 中：直接作为一条历史上入栈。
- 已在 edit group 中：作为子命令加入外层事务，不额外产生历史记录。

Undo/Redo 后同时保证节点标准值、节点轨道、插件读取到的当前值、`IsAnimating` 和后续
渲染快照一致。

**第六阶段：提交后刷新与通知**

只有命令成功执行后才能更新目标实例缓存、根据新轨道更新 `IsAnimating`、触发参数修订
和缓存失效，并发送一次 change 通知。失败路径不得刷新缓存或发送“修改成功”的通知。
完整的 reason 和重入队列属于第 4 步，第 3 步先保证通知时机和次数正确。

#### 3.3.3 普通动画写入的边界

`paramSetValueAtTime` 与 `paramCopy` 不能混用标准值语义：

- `paramSetValueAtTime` 新增或替换指定时间的关键帧。
- 替换同时间关键帧时保留已有插值和 Bezier 手柄，只修改值。
- 新关键帧使用既定的默认或继承插值规则。
- `paramCopy` 复制源标准值，并整体替换目标轨道。
- `paramDeleteAllKeys` 只删除轨道，之后的求值回退到标准值。

所有写入都遵守同一规则：先校验，后修改；失败不留下局部状态。

#### 3.3.4 测试清单与完成状态

现有测试已经覆盖 range 加 offset、自复制、类型不匹配以及关键帧删除的 Undo/Redo。
后续补强时可额外核对：

- 类型不匹配时目标完全不变。
- range 过滤后再加 offset，以及 `[0,0]` 复制全部。
- 空过滤结果和空源轨道都会清空目标轨道，但仍复制标准值。
- 自复制 offset 为 0 和非 0。
- 目标已有轨道时被替换而非合并。
- 插值和 Bezier 手柄完整保留。
- 源有动画、目标 `Animates=0` 时明确失败。
- 非有限 offset、range、时间和值返回 `ErrValue`。
- Undo/Redo 同时恢复标准值、轨道、实例读取结果和 `IsAnimating`。
- 两个同类插件实例复制时不串轨道。
- String/StrChoice 只复制静态值；Parametric 不进入普通轨道。
- 外层 `paramEditBegin/End` 中仍只有一条撤销记录。

完成状态：#6 已满足 Issue #9 的 `paramCopy` 核心验收，即复制操作在 Suite、节点和
撤销视角下是同一次原子替换。本节额外边界属于可选加固；通知时机、重入和缓存统一由
第 4 步处理，不阻塞进入第 4 步。

### 3.4 第 4 步：统一 change 通知和重入保护（已完成）

这一步的目标不是“多调用几次 `instanceChanged`”，而是建立一条统一、可预测的修改
提交流程，使节点值、插件状态、Undo、渲染缓存和 Inspector 对同一次编辑形成一致视图，
同时避免插件在通知回调中再次修改参数造成递归或死锁。

实现记录：

- 节点创建、加载和复制时建立 `NodeId ↔ OFX Instance` 绑定，Undo Add Node 解绑，
  Redo 重新绑定。
- 每实例通知队列按 FIFO drain，嵌套修改只排队 action，不递归进入插件；单参数事件可
  合并，数据命令仍逐条保留，分派上限为 64。
- 静态值、关键帧、delete、copy 和 Parametric 提交后发送 `PluginEdited`；编辑器命令提交
  后发送 `UserEdited`。
- 渲染任务先安装当前值和轨道，再按受影响参数发送与节点时间一致的 `TimeChanged`；
  同一实例、同一参数的重复时间去重。
- 普通 Undo observer 只做 NodeCore → ParamInstance 回读；Undo/Redo/Load 对实际变化的
  参数补发 `UserEdited`，不产生 `PluginEdited` 或新历史。
- 渲染上下文在修改任何镜像或节点数据前取得写锁，并持有到提交结束；插件 action 失败
  按 post-commit error 返回，节点、镜像和历史保留同一份已提交结果，不做局部回滚。
- `InstanceChanged` 由 Begin/End action 包裹且 `outArgs=null`；并发 drain 的队列检查和
  `dispatching` 收尾在同一把锁内完成，失败时保留尚未处理的事件。
- 图生命周期统一处理绑定和解绑；进程唯一 token 同时校验项目、节点和实例，字符串
  指针在实例生命周期内保持有效。
- 重入、UI/时间通知、真实写回、解绑和 workflow 回归均已覆盖。

#### 3.4.1 先区分四种不同行为

此前 `notify_instance_changed` 只负责把插件修改写回节点；真正的 OFX action 入口是
`Instance::instance_changed`。本步已将写回和通知协调起来，实现前仍需区分以下行为：

| 行为 | 作用 | 是否修改节点 | 是否产生 Undo |
| --- | --- | --- | --- |
| 节点写回 | 把 Suite 中的新值、轨道或元数据提交到 `NodeCore` | 是 | 数据编辑通常需要 |
| OFX change action | 调用插件的 `kOfxActionInstanceChanged` | 回调可能继续修改 | 回调修改单独提交 |
| 编辑器通知 | 刷新参数快照、Inspector、缓存和持久化观察者 | 否 | 复用已有历史修订 |
| Undo/Redo 同步 | 重放旧状态并刷新实例视图 | 由命令重放 | 不新增历史记录 |

不能把“写回节点”当成“已发送 OFX action”，也不能在 Undo/Redo 时发送 `PluginEdited`，
否则会把历史重放误判为新编辑并制造循环。历史恢复和加载使用 `UserEdited`，且只通知
实际变化的参数。

相关现有入口：

- `crates/quercus-ofx-plugin/src/suites/param.rs`：Suite 写入入口。
- `crates/quercus-ofx-plugin/src/param.rs`：插件值到节点的写回。
- `crates/quercus-ofx-plugin/src/instance.rs`：Undo 事务和真正的 OFX action。
- `crates/quercus-ofx-plugin/src/node_factory.rs`：按钮等宿主侧编辑入口。
- `crates/quercus-undo/src/global.rs`：已经在栈锁外调用编辑器/持久化观察者。

#### 3.4.2 统一 change reason 语义

| 来源 | OFX reason | 节点处理 | 通知要求 |
| --- | --- | --- | --- |
| Inspector、按钮和宿主 UI | `UserEdited` | 宿主已经写入节点，不重复写回 | 值提交后发送 action |
| 插件调用 Parameter/Parametric Suite | `PluginEdited` | 通过 Undo 命令写回节点 | 节点提交成功后发送 action |
| 节点求值时间变化 | `TimeChanged` | 不写值、不创建 Undo | 使用相同节点时间发送 action |
| Undo、Redo、Load | `UserEdited` | 历史或文档已经写入节点，不重复写回 | 同步后通知实际变化的参数 |

具体约束：

- `paramGetValueAtTime`、导数、积分和关键帧查询是纯查询，不产生任何 change。
- `paramSetValueAtTime` 的关键帧时间不自动等于 action 的 `OfxPropTime`。action 使用当前
  节点求值时间或 render action 时间；UI 写入使用同一时间映射。
- Undo/Redo 重放数据并刷新快照，对实际变化参数发送 `UserEdited`，不新增
  `PluginEdited` 或 Undo 记录。
- 相同值的 no-op 写入不增加数据 revision，不发送重复通知，也不产生空 Undo。

#### 3.4.3 建立统一的提交事件

为每次逻辑修改构造拥有型事件，至少包含：

```text
instance_identity
parameter_name
reason
node_time
render_scale
data_revision
origin（UI、Suite、Undo/Redo、Render）
```

所有普通参数、Parametric 和后续动态元数据修改都经过同一个提交入口。推荐流程：

1. 校验句柄、参数类型、时间、值和当前上下文是否可写。
2. 通过现有 Undo 命令修改节点；子命令立即 redo，使插件回调能读到新值。
3. 更新实例值、`IsAnimating` 和受影响的参数元数据。
4. 记录一个 after-commit change 事件。
5. 在最外层提交边界释放项目锁和事务锁后，分发 OFX action。
6. action 及嵌套修改全部处理完后，统一失效缓存并发布新的编辑器参数快照。

失败规则：

- 校验或节点提交失败：不发送成功通知，不更新 revision，不留下局部缓存状态。
- 插件 action 返回错误：记录并传播错误，但不自动回滚已经成功提交的数据；仍需发布
  一致的新快照，避免节点和 Inspector 永久不一致。
- 通知失败与数据修改失败分开处理，不能为了“看起来原子”而擅自撤销用户数据。

#### 3.4.4 Undo 事务与通知事务的关系

`paramEditBegin/End` 的主要职责是把多个数据命令合并成一条 Undo，并不意味着所有
OFX action 都必须压缩成一次。

- 一次交互只产生一条 Undo 历史。
- 不同参数的必要 `instanceChanged` 仍可分别发送。
- 同一参数在同一逻辑批次中的重复通知可以合并为最新事件，但每个数据修改命令都必须
  保留，不能因合并通知而丢失中间修改对后续回调的影响。
- 一个最外层逻辑批次只发布一次数据 revision 和一次编辑器快照，避免 Inspector 反复
  重建。

现有 `EditTransaction` 已支持子命令立即 redo、最外层 `edit_end` 再记录组合命令。
可以复用这一边界延迟编辑器发布，避免全局 Undo observer 在插件回调尚未结束时看到
中间状态。不要手工重复调用全局 observer。

#### 3.4.5 重入保护模型

在每个 `Instance` 上增加独立的通知状态，而不是使用进程级全局布尔值：

```text
dispatch_depth
is_dispatching
pending_changes: VecDeque<ChangeEvent>
```

工作方式：

1. 最外层提交将事件放入队列并开始 drain。
2. 分发 action 时设置 `is_dispatching`。
3. 插件在 action 中再次修改参数时，数据仍按正常命令提交，但新的 action 不递归调用，
   只追加到 `pending_changes`。
4. 当前 action 返回后按 FIFO 顺序继续处理，直到队列为空。
5. 最外层 drain 结束后统一发布 revision、缓存失效和编辑器快照。

防止无限循环还需要两条规则：

- 相同值的重复写入在数据层直接视为 no-op，切断 A→B→A 的无意义回写。
- 对队列长度或同一逻辑批次的分派次数设置明确上限；插件持续制造不同值时返回或记录
  确定错误，不能无限循环或栈溢出。

通知合并只合并事件，不覆盖数据命令。两个不同插件实例拥有各自队列和守卫，不能相互
抑制通知。

#### 3.4.6 锁与调用边界

调用插件 action 前不得持有以下宿主侧锁：

- 项目或图写锁。
- `EditTransaction` 锁。
- `PARAM_OWNER` 注册表锁。
- 参数值、动画轨道或属性集的锁。

节点命令可以先在锁内完成，但 action 必须在锁外调用。回调需要读取数据时重新获取快照，
不能把 `MutexGuard` 带过插件 FFI。销毁实例前清空待处理事件，回调返回后还要确认实例
身份仍有效，避免销毁过程中的悬垂访问。

#### 3.4.7 worker 和渲染上下文

使用不可变动画快照的 worker 上下文不提供节点写事务：

- `paramSetValue`、`paramSetValueAtTime`、delete、copy 和 Parametric 修改返回明确错误。
- 不创建 Undo，不发送 change，不修改主进程节点。
- 查询继续读取同一个自包含快照，预览、导出、随机 seek 和重试保持一致。

不能只通过 `node_identity == 0` 判断只读，因为主进程渲染也可能安装快照覆盖。应由渲染
上下文显式携带可写性或快照来源。

#### 3.4.8 测试清单与完成标准

至少覆盖：

- UI 修改发送一次 `UserEdited`，不重复写节点或增加 Undo。
- 插件静态值、关键帧、delete、copy 和 Parametric 修改在节点提交后发送一次
  `PluginEdited`。
- `TimeChanged` 不写值、不增加 Undo，action 时间与节点求值时间一致。
- action 中再次修改另一参数时不递归；A→B→A 不会栈溢出，最终值和事件顺序确定。
- no-op 写入被抑制；持续制造不同值的插件触发明确的循环保护。
- `paramEditBegin/End` 中多个命令只有一条 Undo，必要参数通知不丢失，编辑器只发布一次
  最终快照。
- action 返回错误时数据仍一致，错误可观测且没有重复通知。
- Undo/Redo 不新增历史或 `PluginEdited`，对实际变化参数发送 `UserEdited`，实例缓存、
  节点和 Inspector 同步恢复。
- 两个同类插件实例的通知、队列和 revision 互不影响。
- worker 写入返回错误且没有副作用；主进程/worker、预览/导出的查询结果一致。
- 插件在回调中读取项目、参数和属性时不会死锁。

完成标准：每次逻辑编辑只沿着“校验 → 数据提交 → OFX 通知 → 嵌套修改 drain → 编辑器
发布”前进一次；节点、插件、Undo、渲染和 Inspector 不依赖调用时序猜测彼此状态。

### 3.5 第 5 步：增量同步动态参数属性（已完成）

在 Property Suite 写入完成后产生结构化属性变更事件；describe 阶段不触发节点同步。
提取初始节点创建和增量更新共用的“OFX 属性到 Input 元数据”映射：

- Secret → `input::flags::HIDDEN`。
- Enabled → 参数 enabled 元数据及 Inspector 消费接口。
- Label → `Input::display_name`。
- Hint → `tooltip`。
- Min/Max、DisplayMin/Max → 对应范围属性。
- ChoiceOption/ChoiceEnum/ChoiceOrder → 更新该输入的选项列表。

更新命令只快照并替换目标 `Input` 的元数据字段，不重建节点，也不触碰：

- `NodeId` 和稳定输入 `id`。
- `standard_values` 和关键帧轨道。
- 图连接、节点 behavior 和其他输入。
- 当前进行中的参数拖动状态。

编辑器继续通过带 revision 的不可变参数快照获取变化，UI 按 `input_id` 合并，而不是
重置整个参数面板。

实现记录：

- Property Suite 的单值和批量写入在成功后触发 `dynamic_property_changed`，describe
  阶段不触发节点同步。
- Secret、Enabled、Label、Hint、Min/Max、DisplayMin/DisplayMax 和 Choice 选项增量映射到
  目标 `Input`，不重建节点。
- `update_input_metadata_undoable` 只保存并替换输入描述；标准值、关键帧轨道、图连接和
  节点身份不属于该命令，元数据未变化时不产生 Undo。
- `paramEditBegin/End` 可将一组属性修改合并为一条 Undo，Undo/Redo 后同步恢复元数据。
- 端到端测试覆盖全部上述属性，以及一条 Undo、值/轨道/连接保持和节点身份保持。

### 3.6 第 6 步：可序列化的高级轨道行为（已完成）

在 `KeyframeTrack` 上增加独立配置，而不是扩展 `Interpolation`：

```rust
enum ExtrapolationMode {
    Hold,
    Loop,
    PingPong,
    Relative,
}

struct TrackBehavior {
    pre: ExtrapolationMode,
    post: ExtrapolationMode,
}
```

默认 `Hold/Hold`，保证旧项目和现有行为不变。求值分两步：

1. 根据 pre/post 配置把外部时间映射到基础关键帧区间，同时记录周期号、ping-pong
   方向和 relative 偏移。
2. 复用原有 Hold/Linear/Bezier 段求值。

具体规则：

- Loop 使用周期取模，负时间使用欧几里得取模。
- Ping-pong 使用两倍周期并反转方向，端点不重复采样。
- Relative 每周期叠加 `last-first`，向量和颜色逐分量叠加。
- 空轨道回退静态值；单键或零周期轨道固定返回该键值，避免除零。
- 周期边界采用统一的左右导数规则。
- 跨周期积分按周期和关键帧边界拆段求和。
- Ease 仅作为 Bezier 手柄预设，不新增插值类型。

同步扩展项目 XML、worker IPC 和编辑器参数快照，新增字段均提供向后兼容默认值。

实现记录：

- `KeyframeTrack::behavior` 提供独立 pre/post `ExtrapolationMode`，默认 `Hold/Hold`。
- Loop 使用周期取模，PingPong 正反向交替，Relative 每周期累加端点差值；空轨道和单键
  轨道回退为常量。
- `value_at`、`derivative_at` 和 `integral` 共用时间映射；PingPong 反向导数取负，积分按周期
  和关键帧边界拆段，relative 偏移只影响值与积分。
- XML 使用 `pre_extrapolation` / `post_extrapolation` 属性，worker IPC 使用同名字段，编辑器
  快照通过同名参数属性暴露；未知或缺失值回退为 Hold。
- Ease 仍只是 Bezier 手柄预设，没有新增插值类型。
- 测试覆盖子帧、负时间、独立 pre/post、整周期积分、Bezier、颜色分量、空/单键轨道、XML
  和 IPC 往返。

### 3.7 第 7 步：跨路径验收和文档收尾（已完成）

测试分组：

- **数学**：Hold/Linear/Bezier、颜色多分量、反向积分、跨关键帧积分和切线退化。
- **边界**：子帧、负时间、空/单键轨道、非法索引、NaN/Inf、精确关键帧和周期边界。
- **事务**：set/delete/copy 的 Undo/Redo、空目标替换、跨实例复制、通知次数和重入。
- **动态属性**：值、轨道、连接和节点身份保持不变；同类插件实例互不影响。
- **高级行为**：四种模式、pre/post 独立组合、relative 多周期、保存/加载及 IPC 往返。
- **渲染一致性**：主进程/worker、预览/导出、随机 seek、worker 崩溃重试在相同节点
  时间得到相同结果。
- **回归**：静态参数和 Parametric Suite 测试全部保留。

建议验证命令：

```sh
cargo test -p quercus-node -- --test-threads=1
cargo test -p quercus-ofx-plugin -- --test-threads=1
cargo test -p quercus-render
cargo test -p quercus-engine
cargo test -p quercus-engine-rs
cargo test -p quercus-engine --lib worker::process_tests -- --test-threads=1
```

最后同步 `docs/ofx-host-coverage.md`，记录能力矩阵、外推语义和仍不支持的操作。

实现记录：

- worker 使用 `(type_id, instance_key)` 隔离同类插件实例，`OfxJobMsg` 携带稳定实例键，
  重发任务保持相同键。
- 新增最小 `quercus-worker` 启动器，直接复用 `worker_main` 和 `ofx_host_main`，真实进程
  测试不再因缺少二进制而跳过。
- 主进程与 worker 对同一 Relative/PingPong 轨道在负时间、子帧和随机 seek 下得到相同
  像素结果，崩溃重发结果一致。
- 真实进程回归覆盖渲染、进度、取消、并发、崩溃重发、预算耗尽和 backend 参数。
- 仓库验收测试全部通过；第三方 OFX 实机兼容性验证不在本次自动化范围内。

## 4. 推荐提交顺序

按“能力测试 → 数学查询 → 通知 → 动态属性 → 高级轨道 → 跨进程验收”拆分，
避免同时修改 Suite、节点求值、序列化和 UI 快照而难以定位回归。
