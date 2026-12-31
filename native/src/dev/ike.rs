//! Adapt a newly extracted, SHA-256 pinned strongSwan 6.2.0 to this service.
use anyhow::{ensure, Context, Result};
use std::{fs, path::Path};

/// Replace a passage that must occur exactly once in the pinned source.
fn change(path: &Path, anchor: &str, replacement: &str) -> Result<()> {
    let text = fs::read_to_string(path)?;
    ensure!(
        text.matches(anchor).count() == 1,
        "Unexpected source version for {}",
        path.display()
    );
    Ok(fs::write(path, text.replacen(anchor, replacement, 1))?)
}

pub fn adapt(native: &Path, root: &Path) -> Result<()> {
    let source = root.join("src/libcharon");
    let aka = source.join("plugins/eap_aka");
    fs::copy(native.join("ike_card.h"), aka.join("cellular_card.h"))?;
    let plugin = aka.join("eap_aka_plugin.c");
    change(
        &plugin,
        r#"#include <simaka_manager.h>"#,
        r#"#include <simaka_manager.h>
#include "cellular_card.h""#,
    )?;
    change(
        &plugin,
        r#"lib->set(lib, "aka-manager", this->mgr);"#,
        r#"lib->set(lib, "aka-manager", this->mgr);
    if (cellular_fd("CELLULAR_USIM_FD") >= 0) {
        this->mgr->add_card(this->mgr, &cellular_card);
    }"#,
    )?;

    // TS 24.302 7.2.2.1: request the ims APN with the initial IDr. Leave the
    // authenticated identity, gateway match and X.509 validation intact.
    let task = source.join("sa/ikev2/tasks/ike_auth.c");
    // Only explicitly opted-in RFC 5998 sessions advertise mutual EAP.
    // The default profile always requires a valid certificate and initial AUTH.
    change(
        &task,
        r#"		message->add_notify(message, FALSE, EAP_ONLY_AUTHENTICATION,
							chunk_empty);"#,
        r#"        cfg = get_auth_cfg(this, FALSE);
        if (!this->peer_cfg ||
            !streq(this->peer_cfg->get_name(this->peer_cfg), "cellular-wifi") ||
            (cfg && (uintptr_t)cfg->get(cfg, AUTH_RULE_AUTH_CLASS) == AUTH_CLASS_EAP)) {
            message->add_notify(message, FALSE, EAP_ONLY_AUTHENTICATION, chunk_empty);
        }"#,
    )?;
    // Reject an unexpected IDr before any SIM operation. Return an enum for
    // diagnostics. Never log IDr, identity, authentication data or EAP contents.
    change(
        &task,
        r#"				mutual_eap = TRUE;"#,
        r#"                if (this->peer_cfg &&
                    streq(this->peer_cfg->get_name(this->peer_cfg), "cellular-wifi")) {
                    auth_cfg_t *want = get_auth_cfg(this, FALSE);
                    identification_t *expected = want ? want->get(want, AUTH_RULE_IDENTITY) : NULL;
                    eap_payload_t *eap = (eap_payload_t*)message->get_payload(message, PLV2_EAP);
                    if (!eap || eap->get_code(eap) != EAP_REQUEST) {
                        DBG1(DBG_IKE, "IMS peer has no EAP request");
                        goto peer_auth_failed;
                    }
                    if (!expected || !id->equals(id, expected)) {
                        host_t *peer = this->ike_sa->get_other_host(this->ike_sa);
                        if (id->get_type(id) == ID_FQDN &&
                            chunk_equals(id->get_encoding(id), chunk_from_str("ims"))) {
                            DBG1(DBG_IKE, "IMS peer returned APN identity");
                        } else if (id->get_type(id) == ID_IPV4_ADDR &&
                                   chunk_equals(id->get_encoding(id), chunk_from_chars(0, 0, 0, 0))) {
                            DBG1(DBG_IKE, "IMS peer returned zero IPv4 identity");
                        } else if (id->get_type(id) == ID_IPV4_ADDR &&
                                   chunk_equals(id->get_encoding(id), peer->get_address(peer))) {
                            DBG1(DBG_IKE, "IMS peer returned gateway address");
                        } else {
                            DBG1(DBG_IKE, "IMS peer has another identity");
                        }
                        goto peer_auth_failed;
                    }
                }
                mutual_eap = TRUE;"#,
    )?;
    let text = fs::read_to_string(&task)?;
    let line = text
        .lines()
        .find(|row| row.contains("PLV2_ID_RESPONDER, idr);"))
        .context("Unexpected source version for ike_auth.c")?;
    change(
        &task,
        &format!("id_payload = id_payload_create_from_identification(\n{line}"),
        r#"if (first_auth && this->peer_cfg &&
                    streq(this->peer_cfg->get_name(this->peer_cfg), "cellular-wifi")) {
                    identification_t *apn = identification_create_from_string("@ims");
                    id_payload = id_payload_create_from_identification(PLV2_ID_RESPONDER, apn);
                    apn->destroy(apn);
                } else {
                    id_payload = id_payload_create_from_identification(PLV2_ID_RESPONDER, idr);
                }"#,
    )?;

    // A peer address is NOT a journal event. The private collector keeps it in
    // memory until IKE authentication and the child SA have both succeeded.
    let pcscf = source.join("plugins/p_cscf/p_cscf_handler.c");
    change(
        &pcscf,
        r#"#include <networking/host.h>"#,
        r#"#include <networking/host.h>
#include <sys/socket.h>
#include <stdlib.h>"#,
    )?;
    change(
        &pcscf,
        r#"DBG1(DBG_CFG, "received P-CSCF server IP %H", server);"#,
        r#"if (streq(ike_sa->get_name(ike_sa), "cellular-wifi")) {
                const char *v = getenv("CELLULAR_PROXY_FD");
                char *end = NULL;
                long fd = v ? strtol(v, &end, 10) : -1;
                int kind = 0;
                socklen_t len = sizeof(kind);
                if (fd < 3 || fd > 65535 || !end || *end || data.len != 16 ||
                    getsockopt(fd, SOL_SOCKET, SO_TYPE, &kind, &len) ||
                    kind != SOCK_SEQPACKET ||
                    send(fd, data.ptr, data.len, MSG_NOSIGNAL | MSG_DONTWAIT) != data.len) {
                    server->destroy(server);
                    return FALSE;
                }
            }"#,
    )?;

    // Request the gateway certificate per TS 33.402. An empty X.509 CERTREQ
    // (RFC 7296 section 3.7) requests a certificate without enumerating the
    // user's entire system CA set on the air. Authentication is still pinned
    // to the operator FQDN and checked against the local trust roots.
    change(
        &source.join("sa/ikev2/tasks/ike_cert_pre.c"),
        r#"		if (!req)
		{
			/* otherwise add all trusted CA certificates */"#,
        r#"        if (!req && peer_cfg && streq(peer_cfg->get_name(peer_cfg), "cellular-wifi")) {
            req = certreq_payload_create_type(CERT_X509);
        }
        if (!req)
        {
            /* otherwise add all trusted CA certificates */"#,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchors_must_be_unique() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("sample.c");
        fs::write(&file, "one two two\n")?;
        change(&file, "one", "1")?;
        assert_eq!(fs::read_to_string(&file)?, "1 two two\n");
        assert!(change(&file, "two", "2").is_err());
        assert!(change(&file, "three", "3").is_err());
        assert_eq!(fs::read_to_string(&file)?, "1 two two\n");
        Ok(())
    }
}
