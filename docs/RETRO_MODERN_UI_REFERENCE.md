# Retro × Modern UI参考メモ

更新日: 2026-11-25
状態: ユーザー承認後、phase 1のボタン・ズームsliderの質感を実装。ダイヤル導入は未実施。

## 参照元と現状

- 視覚参考: ユーザー添付 `7ff7c5bf5169786b3a15ebb1c979745a.jpg`。画像内の文言や数値は見本であり、Cameraへの機能追加指示や実データではない。
- 実装参考: `/Users/littlebuddha/Desktop/alias/web-components3D`。README、`ui/controls.js`、`ui/alloy.css`を読み取り専用で確認した。参照先は変更していない。
- 現行の正本はrootの`design.md`と`tokens.css`。技術的・暗色・撮影画面優先、シアンのnavigation accent、中央正円shutter、4pt間隔、Safe Areaを定義済み。参考画像と矛盾する点は勝手に上書きしない。
- hallmarkのstudyとして参考の特徴を整理した。frontend-app-builderによる画面concept・実装・描画比較は、方向確認後の別工程。

## 添付画像から取り入れる候補

画像全体は製品画面ではなく、主画面と部品見本を並べたconcept board。採用するのは中央の撮影画面の優先順位と部品の質感であり、説明文・全ダイヤル・見本写真を一画面へ詰め込む構成ではない。

| 観点 | 読み取れる特徴 | Cameraへの適用候補 |
| --- | --- | --- |
| 主画面 | 大きな撮影面＋細い情報帯＋右側操作部 | 既存のportrait下部rail／landscape右railを維持 |
| 色 | チャコール／暗いネイビー、アイボリー文字、少量の真鍮色 | 暗色面を保ち、真鍮色は選択・指標・細いrimに限定。シアンとの役割整理は要確認 |
| 奥行き | 浅い縁、押し込み、金属の反射、刻み | 操作部にのみ薄いCSS表現。映像の上に金属textureや色被りを載せない |
| 数値 | 大きな露出値、小さな短いラベル、目盛り | 既存のmono／tabular numbersを維持。画像だけから正確なfont名を断定しない |
| 操作 | 回転ノブ、細いslider、明確な押下 | 実値と連動する部品に限定し、無効IRIS等を操作可能に見せない |
| 密度 | 部品間はタイトだが、値と主要操作は区別 | 最小44ptの操作領域を維持。狭幅へ大きいダイヤルを常設しない |

基調は暗い撮影用Workbench。真鍮色は小さいaccentであり、参照boardのベージュ背景をアプリ全面へ採用する提案ではない。静止画からmotionは判断できないため、既存のmotion-cutを維持する。正確な色値・font・質感は実装前のconceptで確認する。

## web-components3Dから参考にする点

- `alloy-knob`／`alloy-fader`は0〜100のrangeを基礎にし、数値入力・pointer操作・keyboard操作を持つ。ノブは上下dragとShift微調整を使用し、内部inputのイベントを通知する。
- `alloy-switch`、正円／角形push button、compact／nano、label非表示、CSS変数による寸法変更が参考になる。
- 本体kitはCSS主体。README記載の元sampleにはThree.js／CDN経路があるが、Cameraへそれらを導入する必要はない。ライブ映像のwgpu経路とGPU予算を守る。
- 参照CSSの`:root`、global theme、generic token名をそのままimportするとCameraのtokensを上書きする恐れがある。必要な表現をCamera用のscope／semantic tokensへ適応する。
- 明示的な再利用ライセンスは今回確認できていない。ソースや画像を直接vendor化する前に利用条件を確認する。今回はコピーしていない。

## Camera専用adapterで必要なこと

1. ノブの0〜100を露出の実値として扱わない。シャッター速度・EIは利用可能な段階値のindex、WBは端末範囲、zoomは端末倍率へ変換する。固定絞り・録画中の変更制限は既存capabilityを優先する。
2. 操作中の表示値とnative側の適用済み値を区別する。要求の間引き／直列化、古い応答の無視、失敗時復帰、再表示時snapshot復元を検証する。
3. 部品が内部rangeを持ってもDocumentの正本にはしない。既存のRust Document／camera stateとcommand経路に接続し、別の永続化を増やさない。
4. `aria-label`だけでなく露出の`aria-valuetext`、keyboard、focus、disabled、loading、errorを保証する。日本語・英語・简体中文を維持する。
5. viewport scrollとdragを競合させず、pointer cancel／capture喪失に対応する。double-tap zoom、Safe Area、回転時のはみ出し、シャッター周囲の誤タッチを確認する。
6. 成功したように動くだけのノブ、偽の露出meter、未実装のRAW／AF／HDRを追加しない。画像内の見本文字・写真・タイムコードを製品UIへ流用しない。

## 段階導入案と受け入れ

- 🟢 [Done] 参考画像・参考コードの確認、現行design systemとの衝突点とadapter要件の記録（実装済みという意味ではない）。
- 🟠 [Next] 方向を確認し、既存UIを保持したportrait／landscape conceptを作成する。まずボタン・細いslider・panelの質感を小さい範囲で比較する。
- 🔴 [Later] 実値adapter付きノブをquick adjustmentへ導入。画面を占有する常設大径ダイヤルはデフォルトにしない。設定・Mediaへ共通部品を展開する。
- ⭕️ [Pending] 実iPhoneでnative映像との重なり、片手操作、露出段階値、回転、VoiceOver、連続操作の負荷を確認する。

実装時は320／375／414／768pxとphone landscapeで、横overflow・数値切れ・touch領域・focus・8状態を確認する。撮影／動画を同格に保ち、中央正円shutter・メディア操作・既存設定を退行させない。runtimeを変更していないため、今回はbuild／browser表示／実機試験は行っていない。

<!-- Hallmark study self-review: philosophy 4; hierarchy 4; execution 3 (analysis only); specificity 5; restraint 5; variety 4. -->

## Phase 1実装（2026-11-25）

ユーザーの「まずボタンとスライダーから」に従い、`tokens.css`と`src/style.css`へ追加した。対象はtool rail／環境設定tab／Media header・filterのボタンとzoom range。金属面は小さい部品内のCSS gradientとinset shadowのみ。選択時は細い真鍮色rim、sliderは真鍮色progressとthumb rim。既存のDOM、event、Rust command、保存値、撮影機能は変更しない。

シアンのnavigation/state、録画・error・successの意味色を維持する。hoverは控えめな真鍮色、押下は沈み、focusは既存の高視認ring、disabledは陰影を除去、loadingは既存opacityを使用する。シャッターの正円・位置・撮影state表示と露出stripの透明度には手を加えない。sliderの44px input領域と既存倍率stepを維持し、WebKitとFirefox用のtrack／thumbを定義した。Firefox／実WKWebView表示は未検証。

| 参考との比較点 | 実装と意図的な差 |
| --- | --- |
| チャコール面 | 既存暗色を保持し、操作部だけに浅い陰影を追加 |
| 真鍮の縁 | 選択部の細いrimに限定。全面の金色やシアンの一括置換はしない |
| 精密なslider | 1px trackと小さいthumbを維持。操作領域は縮めない |
| 密度と画面優先 | 既存rail・間隔・Safe Areaを変更しない |
| 表示内容・アイコン | 文言追加／変更なし、fontとicon geometryも保持 |
| 主役の写真・大径ダイヤル | 写真のコピー・偽preview・新ダイヤルは追加しない |

frontend-testing-debuggingを使用。Browser skill未提供（Browser plugin not available）のためPlaywright＋既存Chromeで`http://127.0.0.1:1420/?control-fixture=1`を確認。320×740／375×812／414×896／768×1024／844×390／1100×760でidentity、非空、framework overlayなし、page errorなし、横overflowなし、zoom Home／End・readout、補助button選択、focus、押下・loading・error・success・disabled、設定tab切替を検証。hoverがerror／success色を上書きする既存ルールとの競合を検出し、意味色を優先するruleを追加した。fixtureは実カメラではなく、native映像や実端末の色・操作の受け入れ証拠ではない。consoleは初回のfavicon 404のみ。`npm run build`、`git diff --check`も確認する。

最終結果: 全6viewportの操作・状態テスト、`npm run build`、`git diff --check`が合格。スクリーンショット: `/private/tmp/camera-controls-375.png`、`/private/tmp/camera-controls-844.png`、`/private/tmp/camera-controls-settings.png`。添付画像の元ファイルは現在のDesktop pathに存在せず、会話内の添付を比較元として使用。生成画像は不要な既存部品内の小変更として実施した。ブラウザ証跡は実機ではない。iPhoneのSafe Area・native映像・連続zoom・実touch・VoiceOverの確認はPending。
