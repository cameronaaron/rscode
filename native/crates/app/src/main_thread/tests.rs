use std::io::{Read, Write};
use std::time::{Duration, Instant};

use exthost::extension_management::{UserExtensions, WindowExtensions};
use exthost::frame::{Frame, FrameReader, FrameType, encode_frame};
use exthost::proposed_api::ProposedApi;
use exthost::rpc::{self, Arg, Message, Reply};
use exthost::session::Session;
use exthost::{ExtensionHost, Inbox, proxy_id};
use serde_json::json;

use super::{WorkbenchMainThread, WorkbenchOutbox};

/// mainThreadLanguageFeatures.ts `$resolvePasteFileData`: the bytes of the data transfer's file, read on the session
/// thread once the workbench named the file.
#[test]
fn resolve_paste_file_data_answers_the_files_bytes() {
    let file = std::env::temp_dir().join(format!("resolve-paste-file-data-{}", std::process::id()));
    std::fs::write(&file, b"pasted bytes").unwrap();
    let (host, mut peer) = ExtensionHost::silent(Inbox::default());
    let mut session = Session::new(host);
    let (forward, mut forwarded) = futures::channel::mpsc::unbounded();
    session.forward(crate::main_thread_commands::path, move |request| drop(forward.unbounded_send(request.method)), std::sync::mpsc::channel().1);
    let (requests, mut asked) = futures::channel::mpsc::unbounded();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(std::env::temp_dir(), "1.148.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    session.main_thread = Some(Box::new(WorkbenchMainThread { events: futures::channel::mpsc::unbounded().0, requests, outbox: WorkbenchOutbox::new(std::sync::mpsc::channel().1), content_providers: Default::default(), extensions }));

    let args = vec![Arg::Json(json!(7)), Arg::Json(json!(1)), Arg::Json(json!("file-id"))];
    let request = Message::Request { req: 1, rpc_id: proxy_id("MainThreadLanguageFeatures"), method: "$resolvePasteFileData".into(), args, cancellable: false };
    let mut bytes = Vec::new();
    encode_frame(&Frame { kind: FrameType::Regular, id: 1, ack: 0, data: rpc::encode(&request) }, &mut bytes);
    peer.write_all(&bytes).unwrap();
    std::thread::spawn(move || drop(session.pump(Duration::from_secs(5))));

    let deadline = Instant::now() + Duration::from_secs(5);
    let asked = loop {
        if let Ok(request) = asked.try_recv() {
            break request;
        }
        assert!(Instant::now() < deadline, "the session thread never asked the workbench; forwarded: {:?}", forwarded.try_recv());
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(asked.method, "$resolvePasteFileData");
    asked.reply.send(Ok(json!(file.to_str().unwrap()))).unwrap();

    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = FrameReader::default();
    let mut chunk = vec![0; 64 * 1024];
    let reply = loop {
        if let Some(frame) = reader.next_frame().unwrap() {
            match rpc::decode(&frame.data) {
                Ok(Message::ReplyOk { value, .. }) if frame.kind == FrameType::Regular => break Ok(value),
                Ok(Message::ReplyErr { error, .. }) if frame.kind == FrameType::Regular => break Err(error),
                _ => continue,
            }
        }
        let read = peer.read(&mut chunk).expect("the session answers");
        reader.push(&chunk[..read]);
    };
    std::fs::remove_file(&file).unwrap();
    assert_eq!(reply, Ok(Reply::Buffer(b"pasted bytes".to_vec())));
}

/// mainThreadWorkspace.ts `_onDidChangeWorkspace`: a folder change reaches the session's search folders.
#[test]
fn workspace_folders_sent_by_the_workbench_become_the_sessions_search_folders() {
    let root = std::env::temp_dir();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), root.join("User"), None)));
    let inbox = Inbox::default();
    let waker = inbox.waker();
    let (host, _peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    session.workspace = Some(exthost::main_thread_workspace::MainThreadWorkspace::new(Vec::new(), settings, std::path::Path::new("/app"), waker));
    let (sender, messages) = std::sync::mpsc::channel();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(root.clone(), "1.148.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    let mut main_thread = WorkbenchMainThread { events: futures::channel::mpsc::unbounded().0, requests: futures::channel::mpsc::unbounded().0, outbox: WorkbenchOutbox::new(messages), content_providers: Default::default(), extensions };

    crate::host_sync::HostSync::new(sender).send_workspace_data(&config::workspace::Workspace::folder(root.clone()));
    exthost::main_thread::MainThread::flush(&mut main_thread, &mut session);
    assert_eq!(session.workspace.as_ref().unwrap().file_folders(), [root]);
}

/// mainThreadCommands.ts registers the handler before commandService.ts looks it up
/// after activation. Hold the window queue until both wire messages have arrived.
#[test]
fn command_activation_waits_for_the_forwarded_registration() {
    use super::HostEvent;
    use crate::host_sync::HostSync;
    use futures::channel::mpsc::unbounded;

    let (host, mut peer) = ExtensionHost::silent(Inbox::default());
    let mut session = Session::new(host);
    let (events, mut queue) = unbounded();
    let forward = events.clone();
    session.forward(crate::main_thread_commands::path, move |request| drop(forward.unbounded_send(HostEvent::Request(request))), std::sync::mpsc::channel().1);
    let (sender, messages) = std::sync::mpsc::channel();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(std::env::temp_dir(), "1.151.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    session.main_thread = Some(Box::new(WorkbenchMainThread { events, requests: unbounded().0, outbox: WorkbenchOutbox::new(messages), content_providers: Default::default(), extensions }));
    let mut activation = HostSync::new(sender).call("ExtHostExtensionService", "$activateByEvent", vec![json!("onCommand:example.typescript.answer"), json!(0)]);
    session.flush_main_thread();
    let registration = Message::Request {
        req: 2,
        rpc_id: proxy_id("MainThreadCommands"),
        method: "$registerCommand".into(),
        args: vec![Arg::Json(json!("example.typescript.answer"))],
        cancellable: false,
    };
    let mut bytes = Vec::new();
    for (id, message) in [(1, registration), (2, Message::ReplyOk { req: 1, value: Reply::Empty })] {
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&message) }, &mut bytes);
    }
    peer.write_all(&bytes).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = Vec::new();
    while received.len() < 2 {
        assert!(Instant::now() < deadline);
        session.pump(Duration::from_millis(50)).unwrap();
        session.flush_main_thread();
        assert_eq!(activation.try_recv().unwrap(), None, "completion overtook registration");
        while let Ok(event) = queue.try_recv() {
            received.push(event);
        }
    }
    let mut received = received.into_iter();
    let Some(HostEvent::Request(request)) = received.next() else { panic!("expected registration first") };
    assert_eq!(request.method, "$registerCommand");
    let Some(HostEvent::CommandActivated(reply, result)) = received.next() else { panic!("expected activation") };
    reply.send(result).unwrap();
    assert_eq!(activation.try_recv().unwrap(), Some(Ok(json!(null))));
}

/// mainThreadDocuments.ts `$trySaveDocument` is async: while a save waits, the host's other requests are answered,
/// forwarded ones and another save included. A formatter that awaits one could not finish otherwise, nor the save that
/// waits for it.
#[test]
fn a_waiting_save_holds_back_no_other_request() {
    let (host, mut peer) = ExtensionHost::silent(Inbox::default());
    let mut session = Session::new(host);
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), std::env::temp_dir().join("User"), None)));
    session.files = Some(exthost::main_thread_files::MainThreadFiles::new(&Default::default(), &[], settings, Inbox::default().waker(), std::sync::Arc::new(|_| {})));
    let (answers, replies) = std::sync::mpsc::channel();
    session.forward(crate::main_thread_commands::path, move |request| drop(answers.send((request.req, Ok(json!(request.method))))), replies);
    let (requests, mut asked) = futures::channel::mpsc::unbounded::<super::HostRequest>();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(std::env::temp_dir(), "1.151.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    session.main_thread = Some(Box::new(WorkbenchMainThread { events: futures::channel::mpsc::unbounded().0, requests, outbox: WorkbenchOutbox::new(std::sync::mpsc::channel().1), content_providers: Default::default(), extensions }));
    let mut bytes = Vec::new();
    for (id, proxy, method, path) in [
        (1, "MainThreadDocuments", "$trySaveDocument", "/a.txt"),
        (2, "MainThreadDocuments", "$tryOpenDocument", "/config.json"),
        (3, "MainThreadMessageService", "$showMessage", ""),
        (4, "MainThreadDocuments", "$trySaveDocument", "/b.txt"),
    ] {
        let args = vec![Arg::Json(json!({ "scheme": "file", "path": path }))];
        let request = Message::Request { req: id, rpc_id: proxy_id(proxy), method: method.into(), args, cancellable: false };
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&request) }, &mut bytes);
    }
    peer.write_all(&bytes).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    // As `extension_host_start.rs` runs it.
    let session = std::thread::spawn(move || {
        while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
            session.flush_main_thread();
            session.pump(session.idle_timeout().min(Duration::from_millis(50))).unwrap();
        }
    });

    let mut next = |method: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match asked.try_recv() {
                Ok(request) if request.method == "isDirty" => request.reply.send(Ok(json!(false))).unwrap(),
                Ok(request) => {
                    assert_eq!(request.method, method);
                    break request;
                }
                Err(_) => {
                    assert!(Instant::now() < deadline, "the session never asked for {method}");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    };
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut reader = FrameReader::default();
    let mut host = peer.try_clone().unwrap();
    let provide = std::cell::Cell::new(None);
    let mut answered = |count: usize| {
        let (mut chunk, mut replies) = (vec![0; 64 * 1024], Vec::new());
        while replies.len() < count {
            match reader.next_frame().unwrap() {
                Some(frame) => {
                    if frame.kind != FrameType::Regular {
                        continue;
                    }
                    match rpc::decode(&frame.data) {
                        Ok(Message::ReplyOk { req, value: Reply::Json(value) }) => replies.push((req, value)),
                        Ok(Message::Request { req, method, .. }) if method == "$provideTextDocumentContent" => provide.set(Some(req)),
                        _ => {}
                    }
                }
                None => {
                    let read = peer.read(&mut chunk).expect("the session answers");
                    reader.push(&chunk[..read]);
                }
            }
        }
        replies.sort_by_key(|(req, _)| *req);
        replies
    };
    let first = next("$trySaveDocument");
    next("$tryOpenDocument").reply.send(Ok(json!("opened"))).unwrap();
    let second = next("$trySaveDocument");
    assert_eq!(answered(2), [(2, json!("opened")), (3, json!("$showMessage"))]);
    first.reply.send(Ok(json!(true))).unwrap();
    assert_eq!(answered(1), [(1, json!(true))], "the second save still waits");
    second.reply.send(Ok(json!(false))).unwrap();
    assert_eq!(answered(1), [(4, json!(false))]);

    // A content provider that awaits a save before it answers: its document is opened by a handler that waits for it.
    let mut send = |id, message| {
        let mut bytes = Vec::new();
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&message) }, &mut bytes);
        host.write_all(&bytes).unwrap();
    };
    let request = |req, proxy, method: &str, args: Vec<serde_json::Value>| Message::Request { req, rpc_id: proxy_id(proxy), method: method.into(), args: args.into_iter().map(Arg::Json).collect(), cancellable: false };
    send(5, request(5, "MainThreadDocumentContentProviders", "$registerTextContentProvider", vec![json!(1), json!("virtual")]));
    send(6, request(6, "MainThreadDocuments", "$trySaveDocument", vec![json!({ "scheme": "file", "path": "/c.txt" })]));
    send(7, request(7, "MainThreadDocuments", "$tryOpenDocument", vec![json!({ "scheme": "virtual", "path": "/d.txt" })]));
    let save = next("$trySaveDocument");
    next("hasModel").reply.send(Ok(json!(false))).unwrap();
    save.reply.send(Ok(json!(true))).unwrap();
    assert_eq!(answered(1), [(6, json!(true))], "the open still waits for its provider");
    send(8, Message::ReplyOk { req: provide.get().expect("sent before the save's answer"), value: Reply::Json(json!("text")) });
    let open = next("$tryOpenDocument");
    assert_eq!(open.args[2], json!("text"));
    open.reply.send(Ok(json!("opened"))).unwrap();
    assert_eq!(answered(1), [(7, json!("opened"))]);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    session.join().unwrap();
}

/// A content provider the workbench's queue waits for awaits a save that was answered before: the answer goes out
/// meanwhile, after the messages queued before it.
#[test]
fn a_save_s_answer_goes_out_while_the_queue_waits_for_a_provider() {
    let (host, mut peer) = ExtensionHost::silent(Inbox::default());
    let mut session = Session::new(host);
    let (to_session, messages) = std::sync::mpsc::channel();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(std::env::temp_dir(), "1.151.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    let mut main_thread = WorkbenchMainThread { events: futures::channel::mpsc::unbounded().0, requests: futures::channel::mpsc::unbounded().0, outbox: WorkbenchOutbox::new(messages), content_providers: Default::default(), extensions };
    main_thread.content_providers.register(json!(1), "virtual".into());
    let (save, answer) = std::sync::mpsc::channel();
    main_thread.outbox.lock().unwrap().saves.push((8, answer));
    session.main_thread = Some(Box::new(main_thread));
    let (reply, mut content) = futures::channel::oneshot::channel();
    let message = |proxy, method, args, reply| crate::host_sync::HostMessage { proxy, method, args, reply, cancellable: false, files: None, extensions: None };
    to_session.send(message("ExtHostDocuments", "$acceptModelSaved", Vec::new(), None)).unwrap();
    to_session.send(message("workbench", "resolveTextContent", vec![json!({ "scheme": "virtual", "path": "/a.txt" })], Some(reply))).unwrap();
    to_session.send(message("ExtHostDocuments", "$acceptDirtyStateChanged", Vec::new(), None)).unwrap();
    save.send(Ok(json!(true))).unwrap();
    std::thread::spawn(move || session.flush_main_thread());

    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (mut reader, mut chunk, mut sent, mut provide) = (FrameReader::default(), vec![0; 64 * 1024], Vec::new(), None);
    while sent.len() < 4 {
        let Some(frame) = reader.next_frame().unwrap() else {
            let read = peer.read(&mut chunk).unwrap_or_else(|error| panic!("after {sent:?}: {error}"));
            reader.push(&chunk[..read]);
            continue;
        };
        if frame.kind != FrameType::Regular {
            continue;
        }
        match rpc::decode(&frame.data) {
            Ok(Message::Request { req, method, .. }) => {
                if method == "$provideTextDocumentContent" {
                    provide = Some(req);
                }
                sent.push(method);
            }
            Ok(Message::ReplyOk { req, .. }) => sent.push(format!("answer {req}")),
            _ => {}
        }
    }
    assert_eq!(sent, ["$acceptModelSaved", "$provideTextDocumentContent", "$acceptDirtyStateChanged", "answer 8"]);
    let mut bytes = Vec::new();
    encode_frame(&Frame { kind: FrameType::Regular, id: 1, ack: 0, data: rpc::encode(&Message::ReplyOk { req: provide.unwrap(), value: Reply::Json(json!("text")) }) }, &mut bytes);
    peer.write_all(&bytes).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let content = loop {
        if let Some(content) = content.try_recv().unwrap() {
            break content;
        }
        assert!(Instant::now() < deadline, "the content never came");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(content, Ok(json!("text")));
}
