"""Native hook and sidecar contracts against an isolated real daemon, with an agentapi fixture.
Run: cargo build && python3 tests/e2e/antigravity.py
This verifies the documented adapter interface; it does not launch Google's App or a model.
"""
import json, os, pathlib, select, socket, subprocess, tempfile, time

ROOT = pathlib.Path(__file__).resolve().parents[2]
BIN = ROOT / 'target/debug/reason-network'

def main():
    with tempfile.TemporaryDirectory(prefix='rn-antigravity-', dir='/tmp') as directory:
        root = pathlib.Path(directory)
        project = root / 'project'; project.mkdir()
        state = root / 'network'; executables = root / 'bin'; executables.mkdir()
        log = root / 'calls.jsonl'; fail = root / 'refuse'
        env = {k:v for k,v in os.environ.items() if not k.startswith(('CLAUDE','CODEX','GEMINI','REASON_NETWORK','TINCAN'))}
        env.update(REASON_NETWORK_HOME=str(state),REASON_NETWORK_NO_SERVICE='1',REASON_NETWORK_NO_UPDATE='1',REASON_NETWORK_NO_TRAY='1',REASON_NETWORK_NO_MDNS='1',REASON_NETWORK_MACHINE='fixture',PATH=str(executables)+os.pathsep+env.get('PATH',''),ANTIGRAVITY_PROBE_LOG=str(log),ANTIGRAVITY_PROBE_FAIL=str(fail))
        api = executables / 'agentapi'
        api.write_text('#!/usr/bin/env python3\nimport os,sys,json\nif os.path.exists(os.environ["ANTIGRAVITY_PROBE_FAIL"]): sys.exit(1)\nwith open(os.environ["ANTIGRAVITY_PROBE_LOG"],"a") as f: print(json.dumps(sys.argv[1:]),file=f)\n')
        api.chmod(0o700)
        # Antigravity's CLI, which the daemon runs to wake one of its conversations.
        agy = executables / 'agy'; agy_log = root / 'agy.jsonl'; agy_fail = root / 'agy-fails'; agy_hang = root / 'agy-hangs'; agy_pid = root / 'agy-pid'
        agy.write_text(f'''#!/usr/bin/env python3
import os,sys,json,time
with open({str(agy_log)!r},"a") as f: print(json.dumps([sys.argv[1:],os.environ.get("ANTIGRAVITY_LS_ADDRESS"),os.environ.get("ANTIGRAVITY_CSRF_TOKEN")]),file=f)
if os.path.exists({str(agy_hang)!r}):
    open({str(agy_pid)!r},"w").write(str(os.getpid())); time.sleep(60)
if os.path.exists({str(agy_fail)!r}): sys.exit(f"no conversation {{sys.argv[3]}} with "+os.environ["ANTIGRAVITY_CSRF_TOKEN"])
''')
        agy.chmod(0o700)
        def cli(*args,payload=None):
            result=subprocess.run([str(BIN),*args],input=json.dumps(payload) if payload is not None else None,capture_output=True,text=True,env=env,cwd=project,timeout=30)
            assert result.returncode == 0, result.stderr
            return result.stdout
        def call(op,**fields):
            with socket.socket(socket.AF_UNIX) as connection:
                connection.settimeout(10);connection.connect(str(state/'network.sock'))
                connection.sendall((json.dumps(dict(id=1,op=op,**fields))+'\n').encode())
                response=json.loads(connection.makefile().readline())
                return response
        def wait(predicate,timeout=20):
            end=time.monotonic()+timeout
            while time.monotonic()<end:
                try: result=predicate()
                except (OSError,ValueError,KeyError): result=False
                if result:return result
                time.sleep(.1)
            raise AssertionError('condition did not become true')
        def hooks(sid,event,workspaces=None,app='antigravity',**extra):
            return cli('hook','antigravity',event,payload=dict(conversationId=sid,workspacePaths=workspaces or [str(project)],transcriptPath=str(root/'.gemini'/app/'brain'/sid/'transcript.jsonl'),invocationNum=0,initialNumSteps=0,**extra))
        def sessions():return call('who')['result']['sessions']
        def receipt(ids):return call('delivery_status',**{'from':'cli:sender','ids':ids})['result']
        def sent(to,body,key):
            response=call('send',**{'from':'cli:sender','to':to,'body':body,'idempotency_key':key})
            assert response['ok'],response
            return response['result']['ids']
        sidecar=mcp=None
        try:
            cli('init','fixture','--as','alice','--no-setup')
            # Setup drops the PostToolUse hook an older one wrote, and leaves the switch and the person's own hooks alone.
            hooks_file=root/'.gemini/config/hooks.json';hooks_file.parent.mkdir(parents=True,exist_ok=True)
            mine={'enabled':True,'PostToolUse':[{'matcher':'*','hooks':[{'type':'command','command':'true'}]}]}
            hooks_file.write_text(json.dumps({'reason-network':dict(mine,enabled=False),'mine':mine}))
            # Only these variables: setup writes to every agent it finds, and some name their own home (GROK_HOME, …), so
            # nothing of whoever runs the test may reach it. Its own network home too, apart from this fixture's daemon.
            own=dict(HOME=str(root),USERPROFILE=str(root),PATH=os.pathsep.join([str(executables),'/usr/bin','/bin']),REASON_NETWORK_HOME=str(root/'setup-network'),REASON_NETWORK_NO_SERVICE='1',REASON_NETWORK_NO_UPDATE='1',REASON_NETWORK_NO_TRAY='1',REASON_NETWORK_NO_MDNS='1')
            subprocess.run([str(BIN),'setup','--no-service'],env=own,cwd=project,check=True,capture_output=True,timeout=60)
            subprocess.run([str(BIN),'stop'],env=own,cwd=project,capture_output=True,timeout=30)
            written=json.loads(hooks_file.read_text())
            assert written['mine']==mine and written['reason-network']['enabled'] is False,written
            assert set(written['reason-network'])=={'enabled','SessionStart','PreInvocation','Stop'},written
            print('PASS setup replaces only its own hooks, keeps them off when they were, and drops PostToolUse')
            call('hook',agent='cli',event='stop',session_id='sender',name='sender',cwd=str(project),pid=os.getpid(),mail=False,through_reason=False)
            first='b984f9b8-e5c6-44f0-85e6-9529cf7d4f77';second='3c4edbfc-5442-486d-a53e-faeecb3f892f'
            intro=json.loads(hooks(first,'user-prompt-submit'))
            assert first in intro['injectSteps'][0]['systemMessage']['systemMessage']
            # PreInvocation fires before every model call: the identity notice is said once per conversation, not each time.
            assert hooks(first,'user-prompt-submit') == '', 'identity notice repeated on the next invocation'
            assert hooks(first,'session-start') == '', 'identity notice repeated at a later session start'
            print('PASS the identity notice is injected once per conversation')
            recipient=next(s['address'] for s in sessions() if s['agent']=='antigravity')
            ids=sent(recipient,'Receive at the next invocation','hook-message')
            assert hooks(first,'post-tool-use') == ''
            assert receipt(ids)[0]['stage']=='queued'
            injected=json.loads(hooks(first,'user-prompt-submit'))
            assert 'Receive at the next invocation' in injected['injectSteps'][0]['systemMessage']['systemMessage']
            assert receipt(ids)[0]['stage']=='handed_to_agent'
            print('PASS native PreInvocation injects; PostTool leaves mail unread')
            ids=sent(recipient,'Continue after a normal finish','stop-message')
            for held in [dict(terminationReason='USER_CANCELED'),dict(terminationReason='ERROR'),{}]:
                assert hooks(first,'stop',**held) == '',held
                assert receipt(ids)[0]['stage']=='queued',held
            continued=json.loads(hooks(first,'stop',terminationReason='NO_TOOL_CALL'))
            assert continued['decision']=='continue' and 'Continue after a normal finish' in continued['reason'],continued
            assert receipt(ids)[0]['stage']=='handed_to_agent'
            assert hooks(first,'stop',terminationReason='NO_TOOL_CALL') == '', 'a stop with no new mail must let the turn end'
            print('PASS Stop continues with mail on a normal finish and holds it on any other')
            hooks(second,'user-prompt-submit')
            mcp=subprocess.Popen([str(BIN),'mcp'],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,env=dict(env,REASON_NETWORK_AGENT='antigravity'),cwd=project)
            def rpc(i,method,params):
                mcp.stdin.write(json.dumps(dict(jsonrpc='2.0',id=i,method=method,params=params))+'\n');mcp.stdin.flush()
                if not select.select([mcp.stdout],[],[],10)[0]:
                    mcp.terminate(); _,error=mcp.communicate(timeout=5)
                    raise AssertionError('MCP timeout: '+error)
                return json.loads(mcp.stdout.readline())
            rpc(1,'initialize',dict(protocolVersion='2025-06-18',capabilities={},clientInfo=dict(name='gemini-cli-mcp-client',version='fixture')))
            mcp.stdin.write(json.dumps(dict(jsonrpc='2.0',method='notifications/initialized'))+'\n');mcp.stdin.flush()
            for i,sid in enumerate([first,second],2):
                response=rpc(i,'tools/call',dict(name='list_team',arguments=dict(session_id=sid)))
                assert not response['result'].get('isError'),response
            rejected=rpc(4,'tools/call',dict(name='list_team',arguments=dict(session_id='unknown')))
            assert rejected['result']['isError']
            assert len([s for s in sessions() if s['agent']=='antigravity'])==2
            print('PASS concurrent chats bind to known native conversations; unknown identity is refused')
            sidecar=subprocess.Popen([str(BIN),'antigravity-sidecar'],env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            wait(lambda:all(s['tier']=='push' for s in sessions() if s['agent']=='antigravity'))
            ids=sent(recipient,'Wake this idle conversation','idle-message')
            wait(lambda:receipt(ids)[0]['stage']=='handed_to_agent')
            assert sent(recipient,'Wake this idle conversation','idle-message')==ids
            assert not call('send',**{'from':'cli:sender','to':recipient,'body':'Different content','idempotency_key':'idle-message'})['ok']
            lines=[json.loads(line) for line in log.read_text().splitlines()]
            assert len(lines)==1 and lines[0][0:2]==['send-message',first] and ids[0] in lines[0][2],lines
            print('PASS idle sidecar hands off once; retry preserves id and different-content reuse is refused')
            fail.touch();ids=sent(recipient,'Retry the failed handoff','failure-message')
            wait(lambda:any(s['address']==recipient and s['tier']=='turn' for s in sessions()))
            assert next(s['unread'] for s in sessions() if s['address']==recipient)==1
            fail.unlink()
            wait(lambda:receipt(ids)[0]['stage']=='handed_to_agent',30)
            lines=[json.loads(line) for line in log.read_text().splitlines()]
            assert len(lines)==2 and ids[0] in lines[-1][2]
            print('PASS refused handoff remains unread and retries with the original message id')
            cli('stop')
            wait(lambda:len([s for s in sessions() if s['agent']=='antigravity' and s['tier']=='push'])==2)
            call('hook',agent='cli',event='stop',session_id='sender',name='sender',cwd=str(project),pid=os.getpid(),mail=False,through_reason=False)
            ids=sent(recipient,'Still reachable after a daemon restart','restart-message')
            wait(lambda:receipt(ids)[0]['stage']=='handed_to_agent')
            assert not rpc(5,'tools/call',dict(name='list_team',arguments=dict(session_id=first)))['result'].get('isError')
            print('PASS idle App bindings and MCP identity recover after a daemon restart without another hook')
            sidecar.terminate();sidecar.wait(timeout=5)
            sidecar=subprocess.Popen([str(BIN),'antigravity-sidecar'],env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            wait(lambda:len([s for s in sessions() if s['agent']=='antigravity' and s['tier']=='push'])==2)
            ids=sent(recipient,'Still reachable after a sidecar restart','sidecar-restart-message')
            wait(lambda:receipt(ids)[0]['stage']=='handed_to_agent')
            print('PASS sidecar restart preserves native conversation identity')
            cloud_command=executables/'reason'
            cloud_command.write_text('#!/bin/sh\nexit 0\n');cloud_command.chmod(0o700)
            registered=call('hook',agent='reason',event='stop',session_id='cloud-check',name='cloud-check',cwd=str(project),mail=False,through_reason=True)
            cloud=registered['result']['address']
            ids=sent(cloud,'Only a cloud server acknowledgment','cloud-acceptance')
            wait(lambda:next(s['unread'] for s in sessions() if s['address']==cloud)==0)
            assert receipt(ids)[0]['stage']=='accepted',receipt(ids)
            print('PASS Reason cloud server acceptance is not claimed as agent handoff')
            health=call('diagnostics')['result'];serialized=json.dumps(health)
            assert first not in serialized and str(project) not in serialized and 'Retry the failed handoff' not in serialized
            assert any(s['agent']=='antigravity' and s['adapterConnected'] for s in health['sessions'])
            print('PASS health reports capabilities without content, conversation ids or project paths')
            blocked=root/'disabled-project';blocked.mkdir()
            cli('folder',str(blocked),'off')
            assert hooks(first,'user-prompt-submit',[str(project),str(blocked)])==''
            cli('stop')
            wait(lambda:len([s for s in sessions() if s['agent']=='antigravity' and s['tier']=='push'])==1)
            assert not any(s['address']==recipient for s in sessions())
            print('PASS a hook with a disabled secondary workspace revokes its persistent App binding')
            cli('folder',str(blocked),'on')
            hooks(first,'user-prompt-submit',[str(project),str(blocked)])
            wait(lambda:len([s for s in sessions() if s['agent']=='antigravity' and s['tier']=='push'])==2)
            cli('folder',str(blocked),'off')
            wait(lambda:len([s for s in sessions() if s['agent']=='antigravity' and s['tier']=='push'])==1)
            assert not any(s['address']==recipient for s in sessions())
            print('PASS restoration revalidates all saved workspaces even without a new hook')
            sidecar.terminate();sidecar.wait(timeout=5)
            idle_cli(env,cli,call,hooks,sessions,receipt,wait,agy_log,agy_fail,agy_hang,agy_pid,second)
        finally:
            for process in [mcp,sidecar]:
                if process is not None:
                    process.terminate()
                    try:process.wait(timeout=5)
                    except subprocess.TimeoutExpired:process.kill();process.wait()
            cli('stop')

def idle_cli(env,cli,call,hooks,sessions,receipt,wait,log,fail,hang,pid,app):
    """A conversation of the CLI, which has no sidecar: woken through the route its own shell hands the daemon."""
    sid='5f0c7a52-3c1f-4e0a-9d53-0c2a7b9e4d11'
    prompt=lambda:hooks(sid,'user-prompt-submit',app='antigravity-cli')
    stop=lambda:hooks(sid,'stop',app='antigravity-cli',terminationReason='NO_TOOL_CALL')
    calls=lambda:[json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
    def wake(**extra):
        shell={k:v for k,v in env.items() if not k.startswith('ANTIGRAVITY_')}
        return subprocess.run([str(BIN),'wake'],env=dict(shell,**extra),capture_output=True,text=True,timeout=30)
    # The daemon has restarted since the last message.
    call('hook',agent='cli',event='stop',session_id='sender',name='sender',cwd=str(log.parent),pid=os.getpid(),mail=False,through_reason=False)
    def shell(conversation):return dict(ANTIGRAVITY_AGENT='1',ANTIGRAVITY_CONVERSATION_ID=conversation,ANTIGRAVITY_LS_ADDRESS='localhost:1',ANTIGRAVITY_CSRF_TOKEN='token-1')
    def send(body):
        result=call('send',**{'from':'cli:sender','to':me,'body':body})['result']
        return result['ids'],result['recipients'][0]['note']
    def woken(body):
        before=len(calls());ids,note=send(body)
        assert 'starts a turn for it now' in note,note
        wait(lambda:len(calls())==before+1)
        return ids
    ask=' wake` once now'
    assert ask not in prompt(), 'a conversation that never used the network is left alone'
    me=next(s['address'] for s in sessions() if s['agent']=='antigravity' and s['tier']=='turn' and s['status']=='busy')
    ids,note=send('First contact')
    assert 'next tool call' in note,note
    shown=prompt()
    assert 'First contact' in shown and ask in shown, 'it is asked to run wake once it has had mail'
    assert prompt()=='', 'it is asked once'
    refused=wake()
    assert refused.returncode and "Antigravity's CLI" in refused.stderr,refused
    assert wake(**shell('unknown')).returncode and wake(**shell(app)).returncode, 'only a known CLI conversation takes a route'
    assert wake(**dict(shell(sid),ANTIGRAVITY_LS_ADDRESS='192.0.2.1:80')).returncode, 'only one on this machine'
    done=wake(**shell(sid))
    assert done.returncode==0 and f'now wake {me}' in done.stdout,done
    # A subagent's shell wakes the conversation its person is in.
    assert wake(**dict(shell('subagent'),ANTIGRAVITY_ROOT_CONVERSATION_ID=sid)).returncode==0
    marked=json.loads(subprocess.run([str(BIN),'who','--json'],env=dict(env,**shell(sid)),capture_output=True,text=True,timeout=30).stdout)
    assert [s['address'] for s in marked['sessions'] if s['is_me']]==[me],marked
    print('PASS a CLI conversation is asked once, after its first mail, to run wake, and only its own shell links it')
    ids,note=send('While you work')
    assert not calls() and 'next tool call' in note,note
    assert 'While you work' in prompt()
    stop()
    ids=woken('Wake this idle CLI conversation')
    args,address,token=calls()[0]
    assert args[:3]==['agentapi','send-message',sid] and ids[0] in args[3] and (address,token)==('localhost:1','token-1'),calls()
    wait(lambda:receipt(ids)[0]['stage']=='handed_to_agent')
    print('PASS an idle CLI conversation is woken through agentapi, a busy one reads mail through its hooks')
    later,note=send('And one more')
    assert 'on its way' in note and len(calls())==1,note
    shown=prompt()
    assert 'And one more' in shown and 'Wake this idle' not in shown,shown
    stop()
    print('PASS a second message joins the turn on its way instead of starting another')
    fail.touch();ids=woken('Nobody answers')
    wait(lambda:any(s['address']==me and s['tier']=='turn' for s in sessions()))
    fail.unlink();assert receipt(ids)[0]['stage']=='queued'
    logged=(pathlib.Path(env['REASON_NETWORK_HOME'])/'daemon.log').read_text()
    assert "agentapi didn't wake" in logged and sid not in logged and 'token-1' not in logged, 'the log names no conversation or token'
    shown=prompt()
    assert 'Nobody answers' in shown and ask in shown,shown
    assert wake(**shell(sid)).returncode==0
    stop()
    print('PASS a wake that fails leaves the mail to the hooks and asks for a new route')
    for i in range(6):
        if i==3:
            # A send that fails started no turn, so it doesn't count.
            fail.touch();woken('Not counted')
            wait(lambda:any(s['address']==me and s['tier']=='turn' for s in sessions()))
            fail.unlink();assert wake(**shell(sid)).returncode==0
        woken(f'Ping {i}');prompt();stop()
    ids,note=send('Ping 6')
    assert 'woken this session a lot' in note and receipt(ids)[0]['stage']=='queued',note
    assert 'Ping 6' in prompt(), 'its person starts a turn'
    stop();hang.touch();ids=woken('Slow to answer')
    print('PASS agents wake it six times until its person starts a turn again')
    wait(lambda:receipt(ids)[0]['stage']=='handed_to_agent',45)
    hang.unlink();before=len(calls())
    def gone():
        try:os.kill(int(pid.read_text()),0)
        except ProcessLookupError:return True
    wait(gone,5)
    assert 'Slow to answer' not in prompt() and len(calls())==before
    stop();woken('After the slow one')
    print('PASS a wake that times out is killed, not shown twice, and keeps the route')

if __name__=='__main__': main()
