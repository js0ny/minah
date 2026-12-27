#!/bin/sh
# Answers every request of the four protocols alike. Switched by environment variables:
# IGNORE_TERM  survive SIGTERM
# CRASH        die on a prompt
# ASK          raise permission request 900 on a prompt (not on pi); replies go to replies.txt
# WITHDRAW     immediately withdraw request 900 after raising it (Codex/Claude; requires ASK)
# STALL        stop reading once an ACP session is open
# QUICK        complete a codex turn along with the response that starts it
# INTERRUPT    complete an active turn as cancelled when an interrupt arrives
# SETTLE       emit a full turn completion and idle settlement sequence on every prompt
# RECORD_WIRE records native arguments and request frames for explicit wire assertions.
# COMPACT_COMMAND lists an existing compact extension or skill.
case "$1" in
  --acp-probe|--acp-no-fork) ;;
  *)
    env > env.txt
    echo $$ > agent.pid
    [ -n "$IGNORE_TERM" ] && trap '' TERM
    # The tool inherits our stdin, so after a crash writes to it still succeed.
    exec 3<&0
    sleep 300 </dev/null >/dev/null 2>&1 &
    echo $! > tool.pid ;;
esac

[ -n "$RECORD_WIRE" ] && printf '%s\n' "$@" > args.txt
forked_id=s-forked
[ -n "$FORK_REUSES_ID" ] && forked_id=s
pi_session_id=s
for arg do
  [ "$arg" = "--fork" ] && pi_session_id="$forked_id"
done

pi_active=
pi_compact_id=
claude_active=
acp_prompt_id=
codex_thread_id=s
codex_turn_id=

while IFS= read -r line; do
  [ -n "$RECORD_WIRE" ] && printf '%s\n' "$line" >> wire.jsonl
  id=$(printf '%s' "$line" | sed -n 's/.*"\(request_id\|id\)":"\{0,1\}\([^",}]*\)"\{0,1\}.*/\2/p')
  case "$line" in
    *'"type":"control_response"'*|*'"id":900'*) printf '%s\n' "$line" >> replies.txt; continue ;;
  esac
  case "$line" in
    *'"method":"session/cancel"'*)
      if [ -n "$INTERRUPT" ] && [ -n "$acp_prompt_id" ]; then
        echo '{"jsonrpc":"2.0","id":'"$acp_prompt_id"',"result":{"stopReason":"cancelled"}}'
        acp_prompt_id=
      fi
      continue ;;
  esac
  case "$line" in
    *'"type":"control_request"'*)
      echo '{"type":"control_response","response":{"subtype":"success","request_id":"'"$id"'","response":{}}}' ;;
    *'"method":"'*)
      [ -n "$id" ] || continue
      case "$line" in
        *'"turn/steer"'*) printf '%s\n' "$line" >> steers.txt ;;
      esac
      case "$line" in
        *'"method":"initialize"'*)
          case "$1" in
            --acp-no-fork) session_caps='{}' ;;
            *) session_caps='{"fork":{}}' ;;
          esac
          echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"agentCapabilities":{"sessionCapabilities":'"$session_caps"'}}}' ;;
        *'"session/fork"'*)
          echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'"$forked_id"'","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replayed fork history"}}}}'
          echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'"$forked_id"'","update":{"sessionUpdate":"usage_update","used":42,"size":200}}}'
          echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"'"$forked_id"'","models":{"currentModelId":"fork-model"}}}' ;;
        *'"thread/fork"'*)
          codex_thread_id="$forked_id"
          echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"'"$forked_id"'","tokenUsage":{"last":{"totalTokens":42},"modelContextWindow":200}}}'
          echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"thread":{"id":"'"$forked_id"'"},"model":"fork-model"}}' ;;
        *'"thread/compact/start"'*)
          echo '{"jsonrpc":"2.0","id":'"$id"',"result":{}}'
          echo '{"method":"turn/started","params":{"threadId":"'"$codex_thread_id"'","turn":{"id":"compact-turn"}}}'
          echo '{"method":"item/started","params":{"threadId":"'"$codex_thread_id"'","turnId":"compact-turn","item":{"id":"compaction","type":"contextCompaction"}}}'
          echo '{"method":"item/completed","params":{"threadId":"'"$codex_thread_id"'","turnId":"compact-turn","item":{"id":"compaction","type":"contextCompaction"}}}'
          echo '{"method":"turn/completed","params":{"threadId":"'"$codex_thread_id"'","turn":{"id":"compact-turn","status":"completed"}}}' ;;
        *'"skills/list"'*)
          data='[]'
          [ -n "$COMPACT_COMMAND" ] && data='[{"skills":[{"name":"compact","path":"/skill/SKILL.md","description":"Existing compact"}]}]'
          echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"data":'"$data"'}}' ;;
        *'"session/prompt"'*) acp_prompt_id="$id" ;;
        *'"session/load"'*)
          echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replayed history"}}}}'
          echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"s"}}' ;;
        *)
          echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"s","thread":{"id":"s"},"turn":{"id":"u'"$id"'"},"data":[]}}' ;;
      esac ;;
    *'"type":"user"'*)
      claude_active=1 ;;
    *'"type":"get_commands"'*)
      commands='[]'
      [ -n "$COMPACT_COMMAND" ] && commands='[{"name":"compact","description":"Existing compact","source":"extension"}]'
      echo '{"type":"response","id":"'"$id"'","success":true,"data":{"commands":'"$commands"'}}' ;;
    *'"type":"compact"'*)
      pi_compact_id="$id" ;;
    *'"type":"test_finish_compact"'*)
      case "$line" in
        *'"outcome":"success"'*)
          echo '{"type":"compaction_start","reason":"manual"}'
          echo '{"type":"compaction_end","reason":"manual","result":{"tokensBefore":150000,"estimatedTokensAfter":32000}}'
          echo '{"type":"response","id":"'"$pi_compact_id"'","command":"compact","success":true}' ;;
        *'"outcome":"event_error"'*)
          echo '{"type":"compaction_start","reason":"manual"}'
          echo '{"type":"compaction_end","reason":"manual","errorMessage":"summary failed"}'
          echo '{"type":"response","id":"'"$pi_compact_id"'","command":"compact","success":false,"error":"summary failed"}' ;;
        *)
          echo '{"type":"response","id":"'"$pi_compact_id"'","command":"compact","success":false,"error":"nothing to compact"}' ;;
      esac
      echo '{"type":"response","id":"'"$id"'","success":true}' ;;
    *)
      case "$line" in
        *'"message":"/'*) disposition=handled ;;
        *'"type":"steer"'*|*'"type":"follow_up"'*) disposition=queued ;;
        *) disposition=started ;;
      esac
      echo '{"type":"response","id":"'"$id"'","success":true,"data":{"sessionId":"'"$pi_session_id"'","disposition":"'"$disposition"'"}}' ;;
  esac
  case "$line" in
    *'"turn/start"'*) codex_turn_id="u$id" ;;
  esac
  case "$line" in
    *'"message":"/'*) ;;
    *'"type":"prompt"'*)
      pi_active=1
      [ -n "$SETTLE" ] && echo '{"type":"agent_start"}'
      echo '{"type":"turn_start"}' ;;
  esac
  case "$line" in
    *'"type":"prompt"'*|*'"session/prompt"'*|*'"turn/start"'*|*'"type":"user"'*)
      [ -n "$CRASH" ] && kill -9 $$ ;;
  esac
  [ -n "$QUICK" ] && case "$line" in
    *'"turn/start"'*)
      echo '{"method":"turn/started","params":{"threadId":"'"$codex_thread_id"'","turn":{"id":"u'"$id"'"}}}'
      echo '{"method":"turn/completed","params":{"threadId":"'"$codex_thread_id"'","turn":{"id":"u'"$id"'","status":"completed"}}}'
      codex_turn_id= ;;
  esac
  [ -n "$SETTLE" ] && case "$line" in
    *'"message":"/'*) ;;
    *'"type":"prompt"'*)
      echo '{"type":"turn_end","message":{"stopReason":"stop"}}'
      echo '{"type":"agent_end"}'
      echo '{"type":"agent_settled"}'
      pi_active= ;;
    *'"session/prompt"'*)
      echo '{"jsonrpc":"2.0","id":'"$id"',"result":{"stopReason":"end_turn"}}'
      acp_prompt_id= ;;
    *'"turn/start"'*)
      echo '{"method":"turn/started","params":{"threadId":"'"$codex_thread_id"'","turn":{"id":"u'"$id"'"}}}'
      echo '{"method":"turn/completed","params":{"threadId":"'"$codex_thread_id"'","turn":{"id":"u'"$id"'","status":"completed"}}}'
      codex_turn_id= ;;
    *'"type":"user"'*)
      echo '{"type":"result","subtype":"success","is_error":false}'
      claude_active= ;;
  esac
  [ -n "$INTERRUPT" ] && case "$line" in
    *'"type":"abort"'*)
      if [ -n "$pi_active" ]; then
        echo '{"type":"turn_end","message":{"stopReason":"aborted"}}'
        echo '{"type":"agent_end"}'
        echo '{"type":"agent_settled"}'
        pi_active=
      fi ;;
    *'"subtype":"interrupt"'*)
      if [ -n "$claude_active" ]; then
        echo '{"type":"result","subtype":"error_during_execution","is_error":true,"terminal_reason":"aborted_streaming"}'
        claude_active=
      fi ;;
    *'"turn/interrupt"'*)
      if [ -n "$codex_turn_id" ]; then
        echo '{"method":"turn/completed","params":{"threadId":"'"$codex_thread_id"'","turn":{"id":"'"$codex_turn_id"'","status":"interrupted"}}}'
        codex_turn_id=
      fi ;;
  esac
  [ -n "$ASK" ] && case "$line" in
    *'"session/prompt"'*)
      echo '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"options":[{"optionId":"always","name":"Always","kind":"allow_always"},{"optionId":"once","name":"Once","kind":"allow_once"}]}}' ;;
    *'"turn/start"'*)
      echo '{"id":900,"method":"item/commandExecution/requestApproval","params":{"command":"ls","turnId":"u","itemId":"i"}}'
      [ -n "$WITHDRAW" ] && echo '{"method":"serverRequest/resolved","params":{"requestId":900}}' ;;
    *'"type":"user"'*)
      echo '{"type":"control_request","request_id":"900","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"i","input":{"command":"ls"}}}'
      [ -n "$WITHDRAW" ] && echo '{"type":"control_cancel_request","request_id":"900"}' ;;
  esac
  case "$line" in
    *'"session/new"'*) [ -n "$STALL" ] && exec sleep 300 ;;
  esac
done
