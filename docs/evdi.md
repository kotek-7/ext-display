# EVDI

EVDI は、Linux で仮想ディスプレイを作るためのカーネルモジュールです。典型的には DisplayLink と連携し、OS からは通常の DRM/KMS ディスプレイのように見える仮想出力を作り、その画面更新をユーザー空間ドライバへ渡すために使われます。

DisplayLink デバイスでの代表的な映像経路は次の通りです。

```text
アプリ / compositor
  ↓ 描画
Linux DRM
  ↓ 仮想ディスプレイへの出力
evdi
  ↓ 画面更新イベント + 変更領域 + ピクセルデータ
DisplayLink ユーザー空間ドライバ
  ↓ 圧縮・USB 転送
DisplayLink デバイス
  ↓ USB / USB-C / Thunderbolt 経由の USB データ経路
DisplayLink チップ入りドック
  ↓ HDMI / DisplayPort
モニタ
```

このプロジェクトでは、DisplayLink ハードウェアへ転送する代わりに、EVDI が提供する仮想ディスプレイの framebuffer をホストアプリが直接取得します。通常であれば DisplayLink ユーザー空間ドライバが EVDI を操作して仮想ディスプレイの状態や画面更新を受け取り、圧縮・転送処理へ渡します。このホストアプリは、そのユーザー空間ドライバに相当する位置で EVDI から映像を取得します。

現行のホスト実装では、`libevdi` を通じて EVDI デバイスを開き、仮想出力を接続し、更新イベントを受け取って変更領域のピクセルデータを読み出します。仮想ディスプレイの接続状態は EVDI handle のライフタイムに紐づき、アプリ停止時には `evdi_disconnect` / `evdi_close` によって切断されます。
