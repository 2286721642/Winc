#!/bin/sh
# 远端终端的 $BROWSER 助手：把网址经 OSC 777 发回本机 winc 打开，回环地址自动转发端口。

LC_ALL=C

if [ -z "${WINC_BROWSER_NONCE-}" ]; then
  printf '%s\n' 'winc-browser: missing terminal session token' >&2
  exit 1
fi

if [ "${1-}" = '--' ]; then
  shift
fi

if [ "$#" -eq 0 ]; then
  printf '%s\n' 'Usage: winc-browser <url> ...'
  exit 0
fi

_winc_urlencode() {
  rest=$1
  encoded=
  case $rest in
    *[!A-Za-z0-9/:._~?#@+=-]*)
      while [ -n "$rest" ]; do
        next=${rest#?}
        c=${rest%"$next"}
        rest=$next
        case $c in
          [A-Za-z0-9/._~:-]) encoded=$encoded$c ;;
          *)
            n=$(printf '%d' "'$c")
            encoded=$encoded$(printf '%%%02X' "$((n & 255))")
            ;;
        esac
      done
      ;;
    *)
      encoded=$rest
      ;;
  esac
}

code=0
for url in "$@"; do
  case $url in
    ''|*[[:cntrl:]]*|*[[:space:]]*|*'"'*|*'\'*)
      printf 'winc-browser: invalid url\n' >&2
      code=1
      continue
      ;;
    [Hh][Tt][Tt][Pp]://?*) ;;
    [Hh][Tt][Tt][Pp][Ss]://?*) ;;
    [Mm][Aa][Ii][Ll][Tt][Oo]:?*) ;;
    *)
      printf 'winc-browser: unsupported url: %s\n' "$url" >&2
      code=1
      continue
      ;;
  esac
  _winc_urlencode "$url"
  if ! { printf '\033]777;winc-open-url;nonce=%s;%s\007' "$WINC_BROWSER_NONCE" "$encoded" >/dev/tty; } 2>/dev/null; then
    printf '%s\n' 'winc-browser: terminal is not attached' >&2
    code=1
  fi
done
exit "$code"
