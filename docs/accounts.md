# Accounts

Account profiles group credentials that belong to the same operator. Create a profile in
**Accounts**, then enter one matching email, username, or credential label per line. Matching
uses whole strings and ignores case and surrounding whitespace. OAuth accounts can match on
their returned identity. Credentials with no matching identity or label stay unassigned.

## Assign a credential

Click the profile in a provider’s accounts table to search for and assign a profile. You can also expand a provider credential in **Accounts**. Choose **Match by
identity** to use automatic matching again, or **Unassigned** to opt out. Existing configs that
use tags still work. An explicit assignment overrides a legacy tag match.

Add the endpoint in **Proxies**, enter a username and password if it requires authentication, and save it. Passwords are stored in the vault. Then expand the credential under **Account egress** and assign its proxy. Unassigned credentials never draw from a proxy pool. A credential can choose its own proxy,
inherit its profile's default proxy, or fall back to the provider's egress. Inference uses the
chosen account's egress. The server must be able to reach the proxy endpoint, and requests assigned to an unavailable
proxy fail without using direct egress. Model discovery is a separate control-plane
request and can use the server's own connection.

## Link a client key

In **Keys**, choose **Account owner** when creating or editing a client key. This records ownership
for the operator. The key's model, route, and combo scopes govern access. Give each caller their
own client key and keep provider credentials in the gateway's vault.

Use [provider plans](providers.md#plans-and-prices) to choose which models a provider credential
can use.
