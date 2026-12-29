const hosts = [...document.querySelectorAll('.host-tabs input')]

function selectHost(id) {
    const host = hosts.find((input) => input.id === id)
    if (host) host.checked = true
}

if (navigator.userAgent.includes('Macintosh')) selectHost('apple-silicon')
selectHost(location.hash.slice(1))
window.addEventListener('hashchange', () => selectHost(location.hash.slice(1)))

for (const host of hosts) {
    host.addEventListener('change', () => history.replaceState(history.state, '', '#' + host.id))
}
