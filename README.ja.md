<div align="center">

<img src="ui/assets/icon.svg" width="84" alt="TailnetDesk" />

# TailnetDesk

同じ Tailscale ネットワーク内で接続できる Windows PC を選び、複数のモニターを並べて操作できます。TailnetDesk 専用のアカウントや独自の中継サーバーは不要です。

[![Download — shrimpdev.win](https://img.shields.io/badge/Download-shrimpdev.win-087f75)](https://shrimpdev.win/ja/programs/tailnet-desk/)
[![Checks](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml/badge.svg)](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml)
[![License — GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-365a92)](LICENSE)
[![Version — 1.4.3](https://img.shields.io/badge/Version-1.4.3-365a92)](https://shrimpdev.win/ja/programs/tailnet-desk/)
![Stack — Tauri 2 · Rust](https://img.shields.io/badge/Stack-Tauri_2_%C2%B7_Rust-485260)
![Platform — Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-485260)
![Languages — KO · EN · ZH · JA](https://img.shields.io/badge/Languages-KO_%C2%B7_EN_%C2%B7_ZH_%C2%B7_JA-485260)

**[公式サイト・Windows 版ダウンロード (shrimpdev.win)](https://shrimpdev.win/ja/programs/tailnet-desk/)**

[English](README.md) | [한국어](README.ko.md) | **日本語** | [简体中文](README.zh.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/01-launcher-dark-ja.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/02-launcher-light-ja.png" />
  <img src="docs/screenshots/02-launcher-light-ja.png" alt="同じ Tailscale ネットワーク上の Windows PC と接続状態を表示する TailnetDesk 1.4.0 ランチャー" />
</picture>

</div>

## TailnetDesk のセキュリティ設計（6つの保護層）

リモートアクセスは**初期状態でオフ**です。接続を許可する相手と認証方法を選べます。Windows 10/11 Home、Pro のどちらもホストとビューアーの両方に対応しています。

![接続の指紋、オフライン OTP、タグ、設定ロック、画面保護、ファイル送信確認の概要](docs/screenshots/sec-card-summary-ja.png)

1. **Tailscale 専用 TLS 1.3 と TOFU 指紋固定。** 検証済みの Tailscale IPv4 アドレス帯域（`100.64.0.0/10`、`TCP 41730`）のみで待ち受け、LAN・インターネット・外部共有ノード・サブネットルーター経由の通信を拒否します。全セッションを **TLS 1.3** でエンドツーエンド暗号化し、初回信頼時にホストの **SHA-256 証明書フィンガープリント** を固定（TOFU）。指紋が変化した場合は認証前に接続を即座に中止します。
2. **オフライン OTP 2段階認証と表示専用ワンタイムコード。** ホスト側での毎回承認、無人 **PIN のみ**、**PIN + OTP**、**OTP のみ** から選択できます。標準的な認証アプリでクラウドサーバー不要のオフライン OTP を登録でき、使用直後に失効する期限付き **1回限り接続コード**（オプションで **表示のみ** 固定・24時間認証維持は保存不可）も発行できます。
3. **Tailscale タグによる制限。** **設定 → デバイス管理** でタグを 1 件ずつ登録し、個別に有効・無効を切り替えます。許可ルールが有効な場合は、いずれかに一致する PC のみが一覧に表示され、双方向に接続できます。ブロックが優先され、既存の承認・認証ルールも引き続き適用されます。
4. **設定ロックと Windows Hello 本人確認による保護解除。** PIN または OTP でホストのセキュリティ設定変更をロックでき、リモートセッション中の設定変更権限を **すべての PC / 信頼済み PC のみ / 信頼済み PC + OTP / 許可しない** の4段階で制御します。設定保護の初期化には **Windows Hello または Windows パスワードによる所有者確認** が必要で、リモート接続中はリセットできません。
5. **ホスト画面の暗転保護とショートカットによる即時一時停止。** 遠隔作業中にホストの物理モニターを黒く隠して周囲の視線を遮断でき（ホスト側で事前許可が必要）、現場 PC から **`Ctrl+Alt+Shift+Esc`** で即座に解除できます。**`Ctrl+Alt+Shift+P`** を押すと接続を保ったまま映像・入力・クリップボード・ファイル転送を一括停止でき、常時表示の接続バナーが未確認の一時停止を警告します。
6. **明示的なコピーファイル確認送信と PC 別暗号化セキュリティ記録。** 自動クリップボード同期や **`Ctrl+V`** でローカルファイルが無断送信されることはありません。**クリップボード → コピーしたファイルを送信** で送信先 PC とファイル名・容量を目視確認してから送信し、折りたたんだツールバーにもファイル名や本文を表示しません。ローカル暗号化される **セキュリティ記録** は **PC 別**・**時系列** で閲覧でき、既定の IP マスクとワンクリック拒否に対応します。

![オフライン 6桁 OTP 認証画面・QR 登録・期限付き表示専用ワンタイム接続コード](docs/screenshots/sec-card-02-otp-auth-ja.png)

![設定 → デバイス管理で任意の Tailscale タグを登録して許可またはブロックを選ぶ画面](docs/screenshots/sec-card-03-tag-access-ja.png)

## マルチモニター作業空間と適応型ストリーミング

リモート PC の最大 4 台のモニターを 1 つの分割ビューアーに並べることも、別ウィンドウに分離して端を磁石のようにスナップさせることもできます。

![分割パネルと分離ウィンドウ間のモニター横断ドラッグと折りたたみ式モニターバー](docs/screenshots/card-01-multimonitor-ja.png)

- **モニター間のウィンドウ・アイコン直接ドラッグ。** マウス左ボタンを押したまま、同じリモート PC の **分割表示** パネル間や **別々に分離したビューアーウィンドウ** 間へウィンドウやデスクトップアイコンを直接ドラッグできます。境界線や黒帯をまたいでもドラッグが切れず、Windows スナップを有効にしたまま使えます。
- **折りたたみ式分割モニターバーと 1:1 スクロールバー確保。** **モニターバーを折りたたむ** を有効にすると各画面下に小さなハンドルだけを残して作業領域を広げられ、**実寸 1:1** 表示でも分割線がスクロールバーを隠しません。
- **クイック検索（`Ctrl+Alt+Space`）。** ツールバーで非表示にしたローカルビューアー機能（**画質**・**ズーム**・**ファイル管理**・**クリップボード**・**リモート解像度**・**4K 拡大ルーペ**・**ウィンドウを移動**）をキーボードから即座に呼び出せます。
- **PC 別画質記憶と最小化時の自動省電力。** PC ごとに好みの開始画質を記憶し、**自動** 画質が遅延に応じて滑らかに調整（低速なハードウェアエンコーダー時はソフトウェア H.264 へ自動フォールバック）します。すべてのビューアーウィンドウを最小化すると自動で転送を抑えて負荷と帯域を節約します。
- **分離可能なリアルタイム性能 HUD。** 往復遅延（RTT）、ビューアー待機時間、要求・受信 FPS、映像受信レートをツールバーから切り離して常時確認できます。

![PC 別画質プロファイル・最小化自動省電力・分離型リアルタイム性能 HUD](docs/screenshots/card-02-adaptive-perf-ja.png)

### 日常の作業を快適にする機能

- **アクティブなアプリを別モニターへ移動（`F8`）。** 現在表示していないモニター上のアクティブウィンドウも **F8** で見つけ、別の映像ストリームを開かずに **Enter** で今の画面へ移動できます（**表示**・**元に戻す** 対応）。
- **直感的な分割レイアウト編集。** 境界線のドラッグで比率を変更し、**モニターバッジ** のドロップで挿入・入れ替え、ダブルクリックでメイン画面と交換、右クリックから **再結合** が可能です。
- **精密確認と集中表示。** 必要なときだけ描画する **4K 拡大ルーペ**、1 ペインだけ拡大する **フォーカス**（`Ctrl+Alt+Z`）、表示専用でも位置を示せるクリック透過 **ポインター表示** を備えています。
- **カスタマイズと仮想ディスプレイ。** **ツールバーのカスタマイズ** で表示項目と共通ショートカットを設定でき、**`Ctrl+Alt+Space → 編集`** で PC 別の個人アクション（5 MiB・4096px 以下の静止 PNG/JPEG/WebP/ICO を 64×64 PNG 複製保存）を作成できます。ヘッドレスホスト向けに別売・別途導入の **MttVDD** 仮想ディスプレイにも対応し、ライト／ダーク／システムテーマと 4 言語を切り替えられます。

## ダウンロードとインストール

公式サイトからお好みの言語を選び、Windows 10/11 x64 インストーラーをダウンロードしてください。*（Windows インストーラーは `shrimpdev.win` のみで配布しており、GitHub Releases にはバイナリを添付しません。）*

[English](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어](https://shrimpdev.win/ko/programs/tailnet-desk/) · [简体中文](https://shrimpdev.win/zh/programs/tailnet-desk/) · [日本語](https://shrimpdev.win/ja/programs/tailnet-desk/)

1. 両方の PC に Tailscale と **TailnetDesk 1.4.3** をインストールし、同じ tailnet にサインインします。
2. **ホスト**（操作される PC）で **設定 → 受信セキュリティ → リモートを許可** をオンにします（既定はオフ）。必要に応じて **ファイアウォール規則** をオンにすると、Tailscale アドレス帯域とホストポート用の規則を Windows ファイアウォール COM API で自動構成します。
3. **ビューアー**（手元の PC）からホストを選択し、初回接続時にホスト側へ表示される **SHA-256 フィンガープリント** と照合してから信頼してください。初回指紋を固定（TOFU）し、変化した場合は接続を中止します。
4. ホストで接続を承認するか、事前に無人 PIN・オフライン OTP・期限付きワンタイム接続コードを設定して接続します。

**Tailscale タグで接続先を制限するには**、この PC の **設定 → デバイス管理** で相手に割り当て済みのタグを登録します。すべてのルールを無効にしても、登録したタグは残ります。Tailscale 側のタグ設定は変更しません。

### 1.4.3 の変更点

- **最初のドラッグからスナップを防げます。** リモート PC を更新し、**ツールバーのカスタマイズ → スナップを防ぐ** をオンにしてください。マウスボタンを離すか接続を切ると、Windows の元の設定に戻ります。

## クリップボードと安全なファイル転送

![Ctrl+Alt+Space クイック検索とクリップボードのコピーファイル確認送信ダイアログ](docs/screenshots/card-03-quick-search-clipboard-ja.png)

- **安全な双方向クリップボード同期。** テキストと画像を双方向で共有でき、エクスプローラーでファイルをコピーした際は付随するテキスト・画像形式を抑止してファイルパス漏えいを防ぎます。
- **明示的な「コピーしたファイルを送信」（無断 `Ctrl+V` 送信なし）。** エクスプローラーでコピーした最大 **8 件** の通常ファイルを送る際は、送信先 PC・件数・容量・ファイル名を確認してから送信します。確認前にクリップボードが変わると自動キャンセルされ、フォルダー・シンボリックリンク・ネットワーク共有・偽装制御文字を含むファイル名は拒否されます。
- **非公開の折りたたみツールバー。** 折りたたみ中は転送進捗とコピー方向（**`コピー ↑`** / **`コピー ↓`**）のみを表示し、ファイル名や本文は画面に出しません。
- **ファイル管理（`ファイルを送信` / `ファイルを取得`）。** 左下の **ファイル管理** を開いたまま最大 **10 GiB** までの通常ファイルを別 **TLS 1.3** ストリームで送受信できます。シンボリックリンク・リパースポイントを拒否し、**SHA-256** を検証して保存（自動実行なし）します。

> **権限に関する注意:** 操作権限を許可すると、閲覧側はファイルごとの追加承認なしでファイル送信およびリモートファイル選択による取得を行えます。Windows サービス経由で受信したファイルはログイン中ユーザーのダウンロード内 `TailnetDesk` フォルダーに非昇格コンテキストで保存されます。操作が不要な場合は **表示のみ** モードを使用してください。

## ホスト保護・Windows サービス・低メモリ耐性

![Ctrl+Alt+Shift+Esc で即時解除できるホスト物理画面暗転と Ctrl+Alt+Shift+P 即時一時停止](docs/screenshots/sec-card-05-privacy-curtain-ja.png)

![明示的なコピーファイル確認送信と既定 IP マスク・ワンクリック拒否対応の PC 別暗号化セキュリティ記録](docs/screenshots/sec-card-06-transfer-audit-ja.png)

- **選択式の 24 時間認証維持。** 既定は **毎回確認** です。固定 **24 時間** の認証維持にはホスト側とビューアー側双方の許可が必要で、ワンタイム接続コードでは保存されません。ロック画面・サインイン画面では引き続き無人認証（PIN または OTP）が必要です。**設定 → デバイス管理** からいつでも失効できます。
- **自動ロックと自動解除タイマー。** 最後のセッション切断時に Windows を自動ロックしたり、指定時刻で **リモート許可を自動解除** したり、特定 PC を **表示のみ** に固定できます。
- **Windows サービスと UAC セキュアデスクトップ分離。** ネイティブ Rust の Windows サービスにより再起動後のログイン前接続に対応し、**UAC セキュアデスクトップの遠隔操作** はいつでもオン／オフできます（オフ時は UAC 表示中に画面を隠し入力を停止）。表示のみセッション・クリップボード・ファイル転送はセキュアデスクトップ上で常に遮断されます。
- **オプションの `Ctrl+Alt+Del`（`SoftwareSASGeneration`）範囲。** インストール時に有効化すると Session 0 サービスが承認済み操作セッション向けに `SendSAS` を送信できますが、同 PC 上の他アプリを含む全サービスも要求可能になる点を確認してから有効にしてください。
- **画面復旧と低メモリ耐性。** セッション中は画面スリープを抑止し、ホストの空きメモリが低下するとフレーム送信を抑えるか一時停止して回復後に最新フレームを再送します。ビューアー最小化時は映像メモリを解放します。

## 悪用防止・プライバシー・正直な制限事項

所有している PC または明示的な許可を得た PC でのみ使用してください。無断インストールや監視目的での使用は禁止します。

- **外部アカウント 0・独自中継サーバー 0・テレメトリ 0。** Tailscale 上で **TLS 1.3** 通信を行い、利用統計は一切収集しません。直接 P2P 接続が遮断されたネットワークでは、暗号化済みのまま [Tailscale の DERP 中継サーバー](https://tailscale.com/docs/reference/derp-servers) を経由する場合があります。
- **ローカル暗号化保存と安全なランタイム。** 設定・指紋・TOTP シークレット・セキュリティ記録はローカル PC のみに保存され **Windows DPAPI** で保護されます。リリースビルドは起動前に `WEBVIEW2_*` 上書き環境変数を除去し、更新確認は手動のみ（自動通信なし）です。
- **正直な制限事項:**
  - **Windows 10/11 x64 専用**（Home・Pro 両対応／macOS・Linux・モバイル・Web 非対応）。
  - 両 PC に **Tailscale** の導入とログインが必要です（Tailscale Inc. とは無関係の独立プロジェクト）。
  - **音声（オーディオ）は転送しません**（作業・開発・PC 管理向けであり高速ゲーム用途は非推奨）。
  - **MttVDD 仮想ディスプレイ** は同梱されず別途インストールが必要です。
  - **コード署名状況:** SignPath Foundation の無料オープンソース署名プログラムへ応募予定（**`SignPath planned`**）のため、現行インストーラーは未署名です。
- 権限モデルと脆弱性の非公開報告は [SECURITY.md](SECURITY.md) を参照してください。

## ソースからのビルド

Windows x64 環境に rustup（MSVC）、Visual Studio C++ ビルドツール、Windows SDK、WebView2、Node.js 22 以上と npm、ポリシー検査用 Python 3.11 以上を導入します。[rust-toolchain.toml](rust-toolchain.toml) により、このプロジェクトでは Rust 1.101.0 が選択されます。最小サポートバージョンは 1.92 のままです。リポジトリルートで実行します。

```powershell
npm ci --ignore-scripts
cargo test --workspace --locked
npm run build
```

`npm run build` はサービスと元の NSIS インストーラーを `target/release/bundle/nsis/` に保持したまま、ラップ・検証済みの最終インストーラーを `target/release/bundle/modern/` に生成します。再ビルドせず検証のみ行う場合は `npm run build -- -VerifyOnly` を実行してください。詳細は [CONTRIBUTING.md](CONTRIBUTING.md) と [CHANGELOG.md](CHANGELOG.md) をご覧ください。

## ライセンス

Copyright © 2026 shrimpdev.

[GNU GPL-3.0-only](LICENSE) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
