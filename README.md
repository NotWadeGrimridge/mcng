# mcng

Brightness/contrast control for external monitors on Linux.

## Usage

Start the daemon with `mcng daemon` or use the provided [systemd service](mcng.service).

`mcng brightness --display <number/name> [+/-] <value>`. Combined mode uses contrast control for beyond 0 dimming.

Get monitor details with `mcng list`.

## Example

I use this on Hyprland:

```
bindel = ,XF86MonBrightnessUp, exec, value=$(mcng combined -d 1 -- +5); swayosd-client --custom-icon "display-brightness-symbolic" --custom-progress $(echo "scale=2; $value / 150" | bc) --custom-progress-text="$value%"
bindel = ,XF86MonBrightnessDown, exec, value=$(mcng combined -d 1 -- -5); swayosd-client --custom-icon "display-brightness-symbolic" --custom-progress $(echo "scale=2; $value / 150" | bc) --custom-progress-text="$value%"
```
