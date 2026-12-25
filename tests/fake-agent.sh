#!/bin/sh
# Answers every request of the four protocols alike. Switched by environment variables:
# IGNORE_TERM  survive SIGTERM
# CRASH        die on a prompt
# ASK          raise permission request 900 on a prompt (not on pi); replies go to replies.txt
# STALL        stop reading once an ACP session is open
# QUICK        complete a codex turn along with the response that starts it
env > env.txt
echo $$ > agent.pid
[ -n "$IGNORE_TERM" ] && trap '' TERM
# The tool inherits our stdin, so after a crash writes to it still succeed.
exec 3<&0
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
        echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"s","thread":{"id":"s"},"turn":{"id":"u'"$id"'"},"data":[]}}' ;;
      esac ;;
    *'"type":"user"'*) ;;
    *)
      case "$line" in
        *'"message":"/'*) disposition=handled ;;
        *'"type":"steer"'*|*'"type":"follow_up"'*) disposition=queued ;;
        *) disposition=started ;;
      esac
      echo '{"type":"response","id":"'"$id"'","success":true,"data":{"sessionId":"s","disposition":"'"$disposition"'"}}' ;;
  esac
  case "$line" in
    *'"message":"/'*) ;;
    *'"type":"prompt"'*) echo '{"type":"turn_start"}' ;;
  esac
  case "$line" in
    *'"type":"prompt"'*|*'"session/prompt"'*|*'"turn/start"'*|*'"type":"user"'*)
      [ -n "$CRASH" ] && kill -9 $$ ;;
  esac
  [ -n "$QUICK" ] && case "$line" in
    *'"turn/start"'*)
      echo '{"method":"turn/started","params":{"threadId":"s","turn":{"id":"u'"$id"'"}}}'
      echo '{"method":"turn/completed","params":{"threadId":"s","turn":{"id":"u'"$id"'"}}}' ;;
  esac
  [ -n "$ASK" ] && case "$line" in
    *'"session/prompt"'*)
      echo '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"options":[{"optionId":"always","name":"Always","kind":"allow_always"},{"optionId":"once","name":"Once","kind":"allow_once"}]}}' ;;
    *'"turn/start"'*)
      echo '{"id":900,"method":"item/commandExecution/requestApproval","params":{"command":"ls","turnId":"u","itemId":"i"}}' ;;
    *'"type":"user"'*)
      echo '{"type":"control_request","request_id":"900","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"i","input":{"command":"ls"}}}' ;;
  esac
  case "$line" in
    *'"session/new"'*) [ -n "$STALL" ] && exec sleep 300 ;;
  esac
done
