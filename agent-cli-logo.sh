#!/usr/bin/env bash
# AGENT CLI 起動ロゴ
#
#   ./agent-cli-logo.sh [--theme ocean|ember|matrix] [--tagline "v1.0.0"]
#                       [--anim decode|sweep|glitch|flow|random] [--no-anim]
#
#   decode  ランダムな文字が左から順にロゴへ変わる (標準)
#   sweep   光の帯が走る
#   glitch  ノイズで乱れた状態から像が安定する
#   flow    グラデーションの色が流れる
#
# 端末の幅・色数・文字コードに合わせて表示を自動で切り替えます。
# NO_COLOR が設定されている場合や、出力先が端末でない場合は色なしで表示します。

theme=ocean
tagline=""
anim=decode

while [ $# -gt 0 ]; do
  case "$1" in
    --theme)   theme="${2:-}"; shift ;;
    --tagline) tagline="${2:-}"; shift ;;
    --anim)    anim="${2:-}"; shift ;;
    --no-anim) anim=none ;;
    -h|--help) sed -n '2,13s/^# \{0,1\}//p' "$0"; exit 0 ;;
    *) echo "不明なオプション: $1" >&2; exit 2 ;;
  esac
  [ $# -gt 0 ] && shift
done

case "$anim" in
  random) styles=(decode sweep glitch flow); anim=${styles[RANDOM % 4]} ;;
  decode|sweep|glitch|flow|none) ;;
  *) echo "不明なアニメーション: $anim (decode / sweep / glitch / flow / random)" >&2; exit 2 ;;
esac

# グラデーションの 3 色 (R G B)。ここを変えれば配色を変更できます。
case "$theme" in
  ocean)  stops=(0 245 212    0 150 255    150 90 255) ;;
  ember)  stops=(255 214 70   255 110 50   235 40 110) ;;
  matrix) stops=(190 255 120  40 220 110   0 140 120) ;;
  *) echo "不明なテーマ: $theme (ocean / ember / matrix)" >&2; exit 2 ;;
esac

AGENT=(
' █████╗  ██████╗ ███████╗███╗   ██╗████████╗'
'██╔══██╗██╔════╝ ██╔════╝████╗  ██║╚══██╔══╝'
'███████║██║  ███╗█████╗  ██╔██╗ ██║   ██║   '
'██╔══██║██║   ██║██╔══╝  ██║╚██╗██║   ██║   '
'██║  ██║╚██████╔╝███████╗██║ ╚████║   ██║   '
'╚═╝  ╚═╝ ╚═════╝ ╚══════╝╚═╝  ╚═══╝   ╚═╝   '
)
CLI=(
' ██████╗██╗     ██╗'
'██╔════╝██║     ██║'
'██║     ██║     ██║'
'██║     ██║     ██║'
'╚██████╗███████╗██║'
' ╚═════╝╚══════╝╚═╝'
)

# --- 端末の判定 -------------------------------------------------------------
case "${LC_ALL:-${LC_CTYPE:-${LANG:-}}}" in
  *[Uu][Tt][Ff]8*|*[Uu][Tt][Ff]-8*) utf8=1 ;;
  *) utf8=0 ;;
esac
probe='█'
[ "${#probe}" -eq 1 ] || utf8=0

tty=0; cols=80; lines=24
if [ -t 1 ]; then
  tty=1
  cols=$(tput cols 2>/dev/null) || cols=80
  lines=$(tput lines 2>/dev/null) || lines=24
fi

depth=0
if [ "$tty" = 1 ] && [ -z "${NO_COLOR:-}" ] && [ "${TERM:-dumb}" != dumb ]; then
  case "${COLORTERM:-}" in
    truecolor|24bit) depth=24 ;;
    *) [ "$(tput colors 2>/dev/null || echo 0)" -ge 256 ] && depth=8 ;;
  esac
fi

# --- 端末幅に合わせたレイアウト ----------------------------------------------
art=()
if [ "$utf8" = 0 ]; then
  art=('>_ AGENT CLI')
elif [ "$cols" -ge 70 ]; then
  for i in 0 1 2 3 4 5; do art+=("${AGENT[i]}   ${CLI[i]}"); done
elif [ "$cols" -ge 48 ]; then
  art=("${AGENT[@]}" "${CLI[@]}")
else
  art=('▌▌ AGENT CLI')
fi

rows=${#art[@]}
width=0
for l in "${art[@]}"; do [ "${#l}" -gt "$width" ] && width=${#l}; done

# --- 描画 -------------------------------------------------------------------
set_color() { # r g b -> $esc
  if [ "$depth" = 24 ]; then
    esc=$'\e['"38;2;$1;$2;$3m"
  else
    esc=$'\e['"38;5;$((16 + 36*(($1*5+127)/255) + 6*(($2*5+127)/255) + ($3*5+127)/255))m"
  fi
}

# 左上から右下へのグラデーションを先に計算しておく
span=$((width + rows * 2))
pr=(); pg=(); pb=()
for ((p = 0; p <= span; p++)); do
  t=$((p * 2000 / span)); k=0
  [ "$t" -ge 1000 ] && { k=3; t=$((t - 1000)); }
  pr[p]=$(( (stops[k]   * (1000-t) + stops[k+3] * t) / 1000 ))
  pg[p]=$(( (stops[k+1] * (1000-t) + stops[k+4] * t) / 1000 ))
  pb[p]=$(( (stops[k+2] * (1000-t) + stops[k+5] * t) / 1000 ))
done

if [ "$utf8" = 1 ]; then noise='01<>/\|#$%&*+=?░▒▓▚▞'; else noise='01<>/\|#$%&*+=?'; fi

# draw <演出> <進み具合>   演出 final は完成形
draw() {
  local mode=$1 n=$2 out="" y x p q c line r g b d w last pad
  for ((y = 0; y < rows; y++)); do
    line=${art[y]}; last=""; pad="  "
    if [ "$mode" = glitch ] && [ $((RANDOM % 12)) -lt "$n" ]; then
      printf -v pad '%*s' $((RANDOM % 5)) ''
    fi
    out+=$'\e[K'$pad
    for ((x = 0; x < ${#line}; x++)); do
      c=${line:x:1}
      if [ "$c" = " " ]; then out+=" "; continue; fi
      p=$((x + y * 2)); q=$p
      if [ "$mode" = flow ]; then
        q=$(( (p + n) % (span * 2) )); [ "$q" -gt "$span" ] && q=$((span * 2 - q))
      fi
      r=${pr[q]} g=${pg[q]} b=${pb[q]}
      case "$c" in
        [╔╗╚╝═║]) r=$((r*45/100)) g=$((g*45/100)) b=$((b*45/100)) ;; # 影は暗く
      esac
      case "$mode" in
        sweep)
          d=$((n - p)); [ "$d" -lt 0 ] && d=$((-d))
          if [ "$d" -lt 7 ]; then
            w=$(( (7 - d) * 12 ))
            r=$((r + (255-r)*w/100)) g=$((g + (255-g)*w/100)) b=$((b + (255-b)*w/100))
          fi ;;
        decode)
          d=$((n - p))
          if [ "$d" -lt 0 ]; then out+=" "; continue; fi
          if [ "$d" -lt 18 ]; then
            c=${noise:RANDOM % ${#noise}:1}
            r=${pr[p]} g=${pg[p]} b=${pb[p]}
            if [ "$d" -lt 4 ]; then r=$(((r+510)/3)) g=$(((g+510)/3)) b=$(((b+510)/3)); fi
          elif [ "$d" -lt 24 ]; then
            r=$(((r+255)/2)) g=$(((g+255)/2)) b=$(((b+255)/2))
          fi ;;
        glitch)
          if [ $((RANDOM % 40)) -lt "$n" ]; then
            c=${noise:RANDOM % ${#noise}:1}; r=255 g=255 b=255
          elif [ "${#pad}" -lt 2 ]; then r=255 g=60 b=110
          elif [ "${#pad}" -gt 2 ]; then r=60 g=240 b=255
          fi ;;
      esac
      set_color "$r" "$g" "$b"
      [ "$esc" = "$last" ] || { out+=$esc; last=$esc; }
      out+=$c
    done
    out+=$'\e[0m\n'
  done
  printf '%s' "$out"
}

frame() { draw "$1" "$2"; printf '\e[%dA' "$rows"; sleep "$3"; }

echo
if [ "$depth" = 0 ]; then
  for l in "${art[@]}"; do printf '  %s\n' "$l"; done
else
  if [ "$anim" != none ] && [ "$lines" -gt $((rows + 3)) ] && [ "$cols" -ge $((width + 4)) ]; then
    trap 'printf "\e[0m\e[?25h"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    printf '\e[?25l'
    case "$anim" in
      sweep)  for ((h = 0; h < span + 7; h += 5)); do frame sweep "$h" 0.02; done ;;
      decode) for ((h = 2; h < span + 24; h += 4)); do frame decode "$h" 0.02; done ;;
      glitch) for h in 12 12 11 10 9 8 7 0 0 0 9 6 0 0 4 2; do frame glitch "$h" 0.04; done ;;
      flow)   for ((h = 0; h < span * 2; h += 5)); do frame flow "$h" 0.02; done ;;
    esac
  fi
  draw final 0
fi
if [ -n "$tagline" ]; then
  if [ "$depth" = 0 ]; then printf '\n  %s\n' "$tagline"
  else printf '\n  \e[2m%s\e[0m\n' "$tagline"; fi
fi
echo
