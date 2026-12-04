// macOS JavaScript for Automation. SystemConfiguration serializes changes with other writers.
ObjC.import("SystemConfiguration");
ObjC.import("Security");

function checked(success, action) {
    if (!success) throw Error(action + "失败（系统错误 " + $.SCError() + "）");
}

function value(dict, key) {
    return ObjC.unwrap(dict.objectForKey($(key)));
}

function readPath(prefs, path) {
    return ObjC.castRefToObject($.SCPreferencesPathGetValue(prefs, $(path)));
}

function primaryService() {
    for (const family of ["IPv4", "IPv6"]) {
        const state = ObjC.castRefToObject($.SCDynamicStoreCopyValue(null, $("State:/Network/Global/" + family)));
        if (!state.isNil()) {
            const service = value(state, "PrimaryService");
            if (service) return service;
        }
    }
    throw Error("找不到当前网络的默认服务");
}

function update(prefs, service, host, port, previous, commit, apply) {
    const servicePath = "/NetworkServices/" + service;
    if (readPath(prefs, servicePath).isNil()) {
        if (previous) return {lease: null, error: "原网络服务已移除"};
        throw Error("当前网络服务已移除");
    }
    const path = servicePath + "/Proxies";
    const saved = readPath(prefs, path);
    const config = saved.isNil() ? $.NSMutableDictionary.alloc.init : saved.mutableCopy;
    const lease = previous || {service, host, port, wasAbsent: saved.isNil(), before: {}};
    if (!previous) {
        if (value(config, "ProxyAutoConfigEnable") || value(config, "ProxyAutoDiscoveryEnable")) {
            throw Error("此网络使用自动代理，请在需要调试的应用中手动指定 TcpShow 代理");
        }
        if (value(config, "HTTPUser") || value(config, "HTTPSUser")) {
            throw Error("此网络使用带身份验证的代理，请在需要调试的应用中手动指定 TcpShow 代理");
        }
    }

    let changed = false;
    for (const protocol of ["HTTP", "HTTPS"]) {
        const wanted = {};
        wanted[protocol + "Enable"] = 1;
        wanted[protocol + "Proxy"] = host;
        wanted[protocol + "Port"] = port;
        const keys = Object.keys(wanted);
        const pointsHere = keys.every(key => value(config, key) === wanted[key]);
        if (previous) {
            // A change to any part of an endpoint relinquishes this protocol.
            if (!pointsHere || !lease.before[protocol]) continue;
            for (const key of keys) {
                const old = lease.before[protocol][key];
                if (old === undefined) config.removeObjectForKey($(key));
                else config.setObjectForKey($(old), $(key));
            }
        } else {
            if (pointsHere) continue;
            const before = {};
            for (const key of keys) {
                const old = value(config, key);
                if (old !== undefined) {
                    if (typeof old !== "number" && typeof old !== "string" && typeof old !== "boolean") {
                        throw Error("当前代理设置包含无法还原的值，请在调试应用中手动指定代理");
                    }
                    before[key] = old;
                }
                config.setObjectForKey($(wanted[key]), $(key));
            }
            lease.before[protocol] = before;
        }
        changed = true;
    }

    if (changed) {
        if (previous && lease.wasAbsent && Number(config.count) === 0) {
            checked($.SCPreferencesPathRemoveValue(prefs, $(path)), "移除临时代理设置");
        } else {
            checked($.SCPreferencesPathSetValue(prefs, $(path), config), "写入代理设置");
        }
        checked(commit(), "保存代理设置");
    }
    if ((changed || lease.pendingApply) && !apply()) {
        lease.pendingApply = true;
        return {lease, error: "网络设置已保存，但系统暂时无法应用，请重试恢复"};
    }
    return {lease: previous ? null : lease};
}

function run(argv) {
    const previous = JSON.parse(argv[2]);
    const auth = Ref();
    const code = $.AuthorizationCreate(null, null, 0, auth);
    if (code !== 0) throw Error("获取网络设置授权失败（系统错误 " + code + "）");
    try {
        const prefs = $.SCPreferencesCreateWithAuthorization(null, $("TcpShow"), null, auth[0]);
        if (ObjC.castRefToObject(prefs).isNil()) throw Error("无法打开网络设置");
        checked($.SCPreferencesLock(prefs, false), "锁定网络设置");
        try {
            const service = previous ? previous.service : primaryService();
            return JSON.stringify(update(prefs, service, argv[0], Number(argv[1]), previous,
                () => $.SCPreferencesCommitChanges(prefs), () => $.SCPreferencesApplyChanges(prefs)));
        } finally {
            $.SCPreferencesUnlock(prefs);
        }
    } finally {
        $.AuthorizationFree(auth[0], 0);
    }
}
