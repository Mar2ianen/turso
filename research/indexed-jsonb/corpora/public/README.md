# Публичные JSON корпуса

Источник обоих тестовых файлов — [serde-rs/json-benchmark](https://github.com/serde-rs/json-benchmark), upstream commit `17b13dd2d7a5e5fdd5594e847077932f955b5e2b` (dual Apache-2.0/MIT; копии лицензий лежат рядом).

- `canada.json` — GeoJSON контур Канады, 2,251,051 байт; тестируемый путь `$.features[0].properties.name`.
- `citm_catalog.json` — каталог мероприятий, 1,727,204 байта; тестируемый путь `$.performances[0].eventId`.

SHA-256:

```text
f83b3b354030d5dd58740c68ac4fecef64cb730a0d12a90362a7f23077f50d78  canada.json
a73e7a883f6ea8de113dff59702975e60119b4b58d451d518a929f31c92e2059  citm_catalog.json
```

Данные сохранены для воспроизводимости; это не личные сообщения. Источник описывает Canada как GeoJSON с координатами и citm_catalog как крупный JSON benchmark. Основной репозиторий сообщает dual Apache-2.0/MIT лицензирование.
