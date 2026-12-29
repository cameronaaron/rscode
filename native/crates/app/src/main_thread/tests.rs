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
    session.main_thread = Some(Box::new(WorkbenchMainThread::new(requests, WorkbenchOutbox::new(std::sync::mpsc::channel().1, futures::channel::mpsc::unbounded().0), extensions)));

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
    let mut main_thread = WorkbenchMainThread::new(futures::channel::mpsc::unbounded().0, WorkbenchOutbox::new(messages, futures::channel::mpsc::unbounded().0), extensions);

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
    session.main_thread = Some(Box::new(WorkbenchMainThread::new(unbounded().0, WorkbenchOutbox::new(messages, events), extensions)));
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
    session.main_thread = Some(Box::new(WorkbenchMainThread::new(requests, WorkbenchOutbox::new(std::sync::mpsc::channel().1, futures::channel::mpsc::unbounded().0), extensions)));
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

/// Upstream's main thread is async, so a provider can await any request of its own before it answers. Only a second open
/// that needs a provider waits for the first one.
#[test]
fn requests_are_answered_while_an_open_waits_for_its_provider() {
    // Its activation on a scheme with a built-in provider holds no request of the scheme back.
    let watches_files = exthost::scan::ScannedExtension { id: "pub.watches-files".into(), location: std::env::temp_dir(), description: std::sync::Arc::new(json!({ "activationEvents": ["onFileSystem:file"] })) };
    let (host, mut peer) = ExtensionHost::silent(Inbox::default());
    let mut session = Session::new(host);
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), std::env::temp_dir().join("User"), None)));
    session.files = Some(exthost::main_thread_files::MainThreadFiles::new(&Default::default(), &[watches_files], settings, Inbox::default().waker(), std::sync::Arc::new(|_| {})));
    let (answers, replies) = std::sync::mpsc::channel();
    session.forward(crate::main_thread_commands::path, move |request| drop(answers.send((request.req, Ok(json!(request.method))))), replies);
    let (to_session, messages) = std::sync::mpsc::channel();
    let (requests, mut asked) = futures::channel::mpsc::unbounded::<super::HostRequest>();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(std::env::temp_dir(), "1.151.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    session.main_thread = Some(Box::new(WorkbenchMainThread::new(requests, WorkbenchOutbox::new(messages, futures::channel::mpsc::unbounded().0), extensions)));
    std::thread::spawn(move || while session.pump(Duration::from_millis(20)).unwrap_or(false) {});

    let mut ask = |method: &str, answer| {
        let deadline = Instant::now() + Duration::from_secs(5);
        let request = loop {
            match asked.try_recv() {
                Ok(request) => break request,
                Err(_) => assert!(Instant::now() < deadline, "the session never asked for {method}"),
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(request.method, method);
        if method == "$tryOpenDocument" {
            to_session.send(crate::host_sync::HostMessage { proxy: "ExtHostDocumentsAndEditors", method: "$acceptDocumentsAndEditorsDelta", args: Vec::new(), reply: None, cancellable: false, files: None, extensions: None }).unwrap();
        }
        request.reply.send(Ok(answer)).unwrap();
        request.args
    };
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut host = peer.try_clone().unwrap();
    let (mut reader, mut chunk) = (FrameReader::default(), vec![0; 64 * 1024]);
    let mut next = || loop {
        let Some(frame) = reader.next_frame().unwrap() else {
            let read = peer.read(&mut chunk).expect("the session goes on");
            reader.push(&chunk[..read]);
            continue;
        };
        if frame.kind == FrameType::Regular {
            match rpc::decode(&frame.data) {
                Ok(Message::Request { req, method, .. }) => return (method, req),
                Ok(Message::ReplyOk { req, .. }) => return ("answer".into(), req),
                _ => {}
            }
        }
    };
    let mut id = 0;
    let mut send = |message| {
        id += 1;
        let mut bytes = Vec::new();
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&message) }, &mut bytes);
        host.write_all(&bytes).unwrap();
    };
    let request = |req, proxy, method: &str, args: Vec<serde_json::Value>| Message::Request { req, rpc_id: proxy_id(proxy), method: method.into(), args: args.into_iter().map(Arg::Json).collect(), cancellable: false };
    let uri = |scheme, path| vec![json!({ "scheme": scheme, "path": path })];
    let answer = |req| ("answer".to_owned(), req);

    send(request(1, "MainThreadDocumentContentProviders", "$registerTextContentProvider", vec![json!(1), json!("virtual")]));
    assert_eq!(next(), answer(1));
    send(request(2, "MainThreadDocuments", "$tryOpenDocument", uri("virtual", "/a.txt")));
    ask("hasModel", json!(false));
    let (method, provide) = next();
    assert_eq!(method, "$provideTextDocumentContent");

    send(request(3, "MainThreadDocuments", "$tryOpenDocument", uri("virtual", "/b.txt")));
    ask("hasModel", json!(false));
    send(request(4, "MainThreadDocuments", "$tryOpenDocument", uri("file", "/config.json")));
    ask("$tryOpenDocument", json!("opened"));
    assert_eq!(next().0, "$activateByEvent");
    assert_eq!(next().0, "$acceptDocumentsAndEditorsDelta", "the host knows the document before the open answers");
    assert_eq!(next(), answer(4));
    send(request(5, "MainThreadDocuments", "$trySaveDocument", uri("file", "/config.json")));
    ask("isDirty", json!(false));
    ask("$trySaveDocument", json!(true));
    assert_eq!(next(), answer(5));
    send(request(6, "MainThreadMessageService", "$showMessage", Vec::new()));
    assert_eq!(next(), answer(6));
    send(request(7, "MainThreadExtensionService", "$getExtension", vec![json!("pub.name")]));
    assert_eq!(next(), answer(7));

    send(Message::ReplyOk { req: provide, value: Reply::Json(json!("a")) });
    assert_eq!(ask("$tryOpenDocument", json!("opened"))[2], json!("a"));
    assert_eq!(next().0, "$acceptDocumentsAndEditorsDelta");
    assert_eq!(next(), answer(2));
    ask("hasModel", json!(false));
    let (method, provide) = next();
    assert_eq!(method, "$provideTextDocumentContent", "the second one waited for its turn");
    send(Message::ReplyOk { req: provide, value: Reply::Json(json!("b")) });
    assert_eq!(ask("$tryOpenDocument", json!("opened"))[2], json!("b"));
    assert_eq!(next().0, "$acceptDocumentsAndEditorsDelta");
    assert_eq!(next(), answer(3));
}

/// A provider that refuses the bytes ends the save in the workbench too, and the request fails with the provider's error.
#[test]
fn a_save_its_provider_refuses_is_over() {
    use exthost::main_thread::MainThread;
    use futures::StreamExt;
    let (host, _peer) = ExtensionHost::silent(Inbox::default());
    let mut session = Session::new(host);
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), std::env::temp_dir().join("User"), None)));
    session.files = Some(exthost::main_thread_files::MainThreadFiles::new(&Default::default(), &[], settings, Inbox::default().waker(), std::sync::Arc::new(|_| {})));
    let (requests, mut asked) = futures::channel::mpsc::unbounded::<super::HostRequest>();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(std::env::temp_dir(), "1.151.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    let mut main_thread = WorkbenchMainThread::new(requests, WorkbenchOutbox::new(std::sync::mpsc::channel().1, futures::channel::mpsc::unbounded().0), extensions);
    let workbench = std::thread::spawn(move || {
        let mut methods = Vec::new();
        while let Some(request) = futures::executor::block_on(asked.next()) {
            let answer = if request.method == "providerSaveText" { json!([1]) } else { json!(false) };
            request.reply.send(Ok(answer)).unwrap();
            methods.push(request.method);
        }
        methods
    });
    // No layout has this path, so nothing can be written to it.
    let uri = json!({ "scheme": config::service::layout::LAYOUT_SETTINGS_SCHEME, "path": "/" });
    let answer = main_thread.handle(&mut session, "MainThreadDocuments", "$trySaveDocument", &[Arg::Json(uri)]);
    drop(main_thread);
    let Some(Err(error)) = answer else { panic!("the save fails") };
    assert!(error["message"].as_str().unwrap().starts_with("Unable to write file"), "{error}");
    assert_eq!(workbench.join().unwrap(), ["isDirty", "providerSaveText", "providerSaveFailed"]);
}

/// The workbench's queue waits for a content provider, which awaits two saves: one was answered before, the other needs
/// its formatter first. The messages, the formatter's result and the answers pass meanwhile, the queue's own work does not.
#[test]
fn saves_are_answered_while_the_queue_waits_for_a_provider() {
    let (host, mut peer) = ExtensionHost::silent(Inbox::default());
    let mut session = Session::new(host);
    let (to_session, messages) = std::sync::mpsc::channel();
    let extensions = WindowExtensions { builtins: Vec::new(), user: UserExtensions::new(std::env::temp_dir(), "1.151.0"), running: Vec::new(), proposed_api: ProposedApi::unbuilt() };
    let main_thread = WorkbenchMainThread::new(futures::channel::mpsc::unbounded().0, WorkbenchOutbox::new(messages, futures::channel::mpsc::unbounded().0), extensions);
    main_thread.host_requests.content_providers.lock().unwrap().register(json!(1), "virtual".into());
    let [first_save, second_save] = [8, 9].map(|req| {
        let (save, answer) = std::sync::mpsc::channel();
        main_thread.host_requests.outbox.lock().unwrap().saves.push((req, answer));
        save
    });
    session.main_thread = Some(Box::new(main_thread));
    let send = |proxy, method, args| {
        let (reply, answer) = futures::channel::oneshot::channel();
        to_session.send(crate::host_sync::HostMessage { proxy, method, args, reply: Some(reply), cancellable: false, files: None, extensions: None }).unwrap();
        answer
    };
    let _saved = send("ExtHostDocuments", "$acceptModelSaved", Vec::new());
    let contents = ["/a.txt", "/b.txt"].map(|path| send("workbench", "resolveTextContent", vec![json!({ "scheme": "virtual", "path": path })]));
    let _dirty = send("ExtHostDocuments", "$acceptDirtyStateChanged", Vec::new());
    let formatted = send("ExtHostLanguageFeatures", "$provideDocumentFormattingEdits", Vec::new());
    first_save.send(Ok(json!(true))).unwrap();
    std::thread::spawn(move || session.flush_main_thread());

    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut host = peer.try_clone().unwrap();
    let (mut reader, mut chunk) = (FrameReader::default(), vec![0; 64 * 1024]);
    let mut next = || loop {
        let Some(frame) = reader.next_frame().unwrap() else {
            let read = peer.read(&mut chunk).expect("the session goes on");
            reader.push(&chunk[..read]);
            continue;
        };
        if frame.kind == FrameType::Regular {
            match rpc::decode(&frame.data) {
                Ok(Message::Request { req, method, .. }) => return (method, req),
                Ok(Message::ReplyOk { req, .. }) => return ("answer".into(), req),
                _ => {}
            }
        }
    };
    let mut id = 0;
    let mut answer = |req, value| {
        id += 1;
        let mut bytes = Vec::new();
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&Message::ReplyOk { req, value: Reply::Json(value) }) }, &mut bytes);
        host.write_all(&bytes).unwrap();
    };
    let result = |mut receiver: futures::channel::oneshot::Receiver<Result<serde_json::Value, serde_json::Value>>| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(result) = receiver.try_recv().unwrap() {
                return result;
            }
            assert!(Instant::now() < deadline, "no result");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    assert_eq!(next().0, "$acceptModelSaved");
    let (method, provide) = next();
    assert_eq!(method, "$provideTextDocumentContent");
    assert_eq!(next().0, "$acceptDirtyStateChanged");
    let (method, format) = next();
    assert_eq!(method, "$provideDocumentFormattingEdits");
    assert_eq!(next(), ("answer".into(), 8));
    answer(format, json!([]));
    assert_eq!(result(formatted), Ok(json!([])));
    second_save.send(Ok(json!(true))).unwrap();
    assert_eq!(next(), ("answer".into(), 9));
    answer(provide, json!("a"));
    let (method, provide) = next();
    assert_eq!(method, "$provideTextDocumentContent", "the second one waited for its turn");
    answer(provide, json!("b"));
    assert_eq!(contents.map(result), [Ok(json!("a")), Ok(json!("b"))]);
}

/// While a provider holds the queue and a save waits, a folder change is the session's before the host hears of it, and
/// a command's activation completes, behind the registrations that came before it.
#[test]
fn folder_changes_and_activations_pass_a_waiting_provider() {
    use super::HostEvent;

    let root = std::env::temp_dir();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), root.join("User"), None)));
    let inbox = Inbox::default();
    let waker = inbox.waker();
    let (host, mut peer) = ExtensionHost::silent(inbox);
    let mut session = Session::new(host);
    session.workspace = Some(exthost::main_thread_workspace::MainThreadWorkspace::new(Vec::new(), settings, std::path::Path::new("/app"), waker));
    let (events, mut queue) = futures::channel::mpsc::unbounded();
    let forward = events.clone();
    session.forward(crate::main_thread_commands::path, move |request| drop(forward.unbounded_send(HostEvent::Request(request))), std::sync::mpsc::channel().1);
    let (to_session, messages) = std::sync::mpsc::channel();
    let outbox = WorkbenchOutbox::new(messages, events);
    let mut outbox = outbox.lock().unwrap();
    let (_save, answer) = std::sync::mpsc::channel();
    outbox.saves.push((9, answer));
    let host_sync = crate::host_sync::HostSync::new(to_session);
    let _content = host_sync.call("workbench", "resolveTextContent", vec![json!({ "scheme": "virtual", "path": "/a.txt" })]);
    host_sync.send_workspace_data(&config::workspace::Workspace::folder(root.clone()));
    let _activation = host_sync.call("ExtHostExtensionService", "$activateByEvent", vec![json!("onCommand:example.format"), json!(0)]);

    assert!(outbox.send_past_work(&mut session));
    assert_eq!(session.workspace.as_ref().unwrap().file_folders(), [root]);
    assert_eq!(outbox.work.iter().map(|message| message.method).collect::<Vec<_>>(), ["resolveTextContent"]);

    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let (mut reader, mut chunk) = (FrameReader::default(), vec![0; 64 * 1024]);
    let mut sent = Vec::new();
    while sent.last().is_none_or(|(method, _)| method != "$activateByEvent") {
        let Some(frame) = reader.next_frame().unwrap() else {
            let read = peer.read(&mut chunk).expect("the activation is sent");
            reader.push(&chunk[..read]);
            continue;
        };
        if frame.kind == FrameType::Regular && let Ok(Message::Request { req, method, .. }) = rpc::decode(&frame.data) {
            sent.push((method, req));
        }
    }
    assert_eq!(sent[0].0, "$acceptWorkspaceData");
    let registration = Message::Request {
        req: 2,
        rpc_id: proxy_id("MainThreadCommands"),
        method: "$registerCommand".into(),
        args: vec![Arg::Json(json!("example.format"))],
        cancellable: false,
    };
    let mut bytes = Vec::new();
    for (id, message) in [(1, registration), (2, Message::ReplyOk { req: sent.last().unwrap().1, value: Reply::Empty })] {
        encode_frame(&Frame { kind: FrameType::Regular, id, ack: 0, data: rpc::encode(&message) }, &mut bytes);
    }
    peer.write_all(&bytes).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = Vec::new();
    while received.len() < 2 {
        assert!(Instant::now() < deadline, "the activation did not complete");
        session.pump(Duration::from_millis(50)).unwrap();
        outbox.send_past_work(&mut session);
        while let Ok(event) = queue.try_recv() {
            received.push(event);
        }
    }
    assert!(matches!(&received[0], HostEvent::Request(request) if request.method == "$registerCommand"));
    assert!(matches!(received[1], HostEvent::CommandActivated(..)));
}
