#!/bin/sh
# Answers every request of the four protocols alike, and dies on a prompt when `CRASH` is set. With `ASK`,
# a prompt raises permission request 900 (not on pi) and its replies land in `replies.txt`.
env > env.txt
[ -n "$IGNORE_TERM" ] && trap '' TERM
sleep 300 </dev/null >/dev/null 2>&1 &
echo $! > tool.pid
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"\(request_id\|id\)":"\{0,1\}\([^",}]*\)"\{0,1\}.*/\2/p')
  case "$line" in
    *'"type":"control_response"'*|*'"id":900'*) printf '%s\n' "$line" >> replies.txt; continue ;;
  esac
  case "$line" in
    *'"type":"control_request"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"'"$id"'","response":{}}}' ;;
    *'"method":"'*)
      [ -n "$id" ] || continue
      case "$line" in *'"session/prompt"'*) ;; *)
        echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"s","thread":{"id":"s"},"turn":{"id":"u"},"data":[]}}' ;;
      esac ;;
    *'"type":"user"'*) ;;
    *)
      echo '{"type":"response","id":"'"$id"'","success":true,"data":{"sessionId":"s"}}' ;;
  esac
  case "$line" in
    *'"type":"prompt"'*) echo '{"type":"turn_start"}' ;;
  esac
  case "$line" in
    *'"type":"prompt"'*|*'"session/prompt"'*|*'"turn/start"'*|*'"type":"user"'*)
      [ -n "$CRASH" ] && kill -9 $$ ;;
  esac
  [ -n "$ASK" ] || continue
  case "$line" in
    *'"session/prompt"'*)
      echo '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"options":[{"optionId":"always","name":"Always","kind":"allow_always"},{"optionId":"once","name":"Once","kind":"allow_once"}]}}' ;;
    *'"turn/start"'*)
      echo '{"id":900,"method":"item/commandExecution/requestApproval","params":{"command":"ls","turnId":"u","itemId":"i"}}' ;;
    *'"type":"user"'*)
      echo '{"type":"control_request","request_id":"900","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"i","input":{"command":"ls"}}}' ;;
  esac
done
