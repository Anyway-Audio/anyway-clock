# The oscillators' figures

What the data sheets say of the two oscillators, for `[oscillator]` in
clock.toml. None of it is a default: without these keys the clock says
"unknown" and claims class 7 for 10 s at most. Read on 2027-01-01.

## TimeHAT: ECS-TXO53-S3-33-250-BN-TR (ECS Inc., 25 MHz TCXO)

The part is the one the TimeHAT's
[shop page](https://www.tindie.com/products/timeappliances/timehat-i226-nic-with-pps-inout-for-rpi5)
links to. UNVERIFIED: that every board revision carries it (the project
publishes no parts list). Read the marking on yours.

From its [data sheet](https://ecsxtal.com/store/pdf/ECS-TXO53-S3.pdf):

| Figure | Value | Condition |
|---|---|---|
| Frequency against temperature | ±280 ppb | -40 to +85 °C, option BN |
| Holdover, 24 hours | ±40 ppb | at constant temperature, after 48 hours of running |
| Initial tolerance; after reflow | ±1.0 ppm each | 25 °C |
| Against supply; against load | ±0.2 ppm each | ±5 % |
| Ageing | ±1.0 ppm | first year |
| Free running, everything included | ±4.6 ppm | 20 years |
| Allan deviation | not given: UNVERIFIED | leave `adev` and `adev_tau` out until measured |

For clock.toml:

```toml
[oscillator]
kind = "tcxo"
tolerance_ppm = 4.6
```

- `tolerance_ppm` is the figure for an oscillator nothing disciplines: the
  20-year one. With `degraded_class = "aes67"` it gives class 158.
- `holdover_drift_ppb`, left out above, asks for the worst case. 280 is the data sheet's bound
  over the whole temperature range. 40 holds only at a constant temperature,
  which a Pi's case is not. At 280 ppb the error grows by 280 ns a second,
  so class 7 ends after one or two seconds, as AES67's limit is about 521 ns:
  **stating it makes class 7 shorter, not longer, than the drift the clock
  measures itself when nothing is stated.** Leave it out,
  or state a drift measured on their own unit.

## Raspberry Pi crystal (plain-pi)

UNVERIFIED: no figure found. The
[Compute Module 5 data sheet](https://pip-assets.raspberrypi.com/categories/944-raspberry-pi-compute-module-5/documents/RP-008180-DS-7-cm5-datasheet.pdf)
states no tolerance for its crystals. Leave `tolerance_ppm` and
`holdover_drift_ppb` out: the clock then says "unknown", and class 166 where
`degraded_class = "aes67"` applies. A plain-pi has no GNSS lock to hold over
from, so it stays at class 248 anyway.
