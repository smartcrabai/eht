# Session は生成時のProviderに生涯固定

1つのSessionは作成時に選んだProviderに固定され、同一Session内で別Providerへ乗り換えることはできない(モデル切替は同一Provider内の別軸として扱う)。Sessionのオンディスク形式がProviderごとに全く異なり(0001)、無変換で移行する手段がないため。Provider間で会話を引き継ぎたい場合は、新規Session作成+旧履歴の要約注入という別機能として扱う。

## Superseded

ADR-0011 removes the SDK Adapter and Adapter Host layers, but a Session still
stores the jcode provider selection made at creation and reuses it on each turn.
Concrete provider ids use `-p`, synthetic `auto` omits it, and EHT provides no
Session rebind operation, so cross-provider work requires a new Session.
