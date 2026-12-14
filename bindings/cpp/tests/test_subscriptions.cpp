#define BOOST_TEST_MODULE Subscriptions
#include <boost/test/included/unit_test.hpp>

#include <boost/asio.hpp>
#include <boost/asio/experimental/channel.hpp>
#include <boost/asio/spawn.hpp>
#include <ouisync.hpp>
#include <ouisync/service.hpp>
#include "tests/test_utils.hpp"

namespace asio = boost::asio;

BOOST_AUTO_TEST_CASE(network_events) {
    asio::io_context ctx;
    TempDir tempdir;

    auto a_dir = mkdir(tempdir.path() / "a");
    auto b_dir = mkdir(tempdir.path() / "b");

    asio::spawn(ctx, [&] (asio::yield_context yield) {
        ouisync::init_log();

        ouisync::Service a_service(yield.get_executor());
        a_service.start(a_dir, "a", yield);
        auto a_session = ouisync::Session::connect(a_dir, yield);
        a_session.bind_network({"quic/127.0.0.1:0"}, yield);

        ouisync::Service b_service(yield.get_executor());
        b_service.start(b_dir, "b", yield);
        auto b_session = ouisync::Session::connect(b_dir, yield);
        b_session.bind_network({"quic/127.0.0.1:0"}, yield);

        auto b_addr = b_session.get_local_listener_addrs(yield)[0];

        auto subscription = a_session.subscribe_to_network();
        a_session.add_user_provided_peers({ b_addr }, yield);

        // Known
        BOOST_REQUIRE_EQUAL(subscription.async_receive(yield), ouisync::NetworkEvent::peer_set_change);
        {
            auto p = a_session.get_peers(yield)[0];
            BOOST_REQUIRE_EQUAL(p.addr, b_addr);
            BOOST_REQUIRE(
                p.state.get_if<ouisync::PeerState::Known>() != nullptr ||
                p.state.get_if<ouisync::PeerState::Connecting>() != nullptr ||
                p.state.get_if<ouisync::PeerState::Handshaking>() != nullptr ||
                p.state.get_if<ouisync::PeerState::Active>() != nullptr
            );
        }

        // Connecting
        BOOST_REQUIRE_EQUAL(subscription.async_receive(yield), ouisync::NetworkEvent::peer_set_change);
        {
            auto p = a_session.get_peers(yield)[0];
            BOOST_REQUIRE_EQUAL(p.addr, b_addr);
            BOOST_REQUIRE(
                p.state.get_if<ouisync::PeerState::Connecting>() != nullptr ||
                p.state.get_if<ouisync::PeerState::Handshaking>() != nullptr ||
                p.state.get_if<ouisync::PeerState::Active>() != nullptr
            );
        }

        // Handshaking
        BOOST_REQUIRE_EQUAL(subscription.async_receive(yield), ouisync::NetworkEvent::peer_set_change);
        {
            auto p = a_session.get_peers(yield)[0];
            BOOST_REQUIRE_EQUAL(p.addr, b_addr);
            BOOST_REQUIRE(
                p.state.get_if<ouisync::PeerState::Handshaking>() != nullptr ||
                p.state.get_if<ouisync::PeerState::Active>() != nullptr
            );
        }

        // Active
        BOOST_REQUIRE_EQUAL(subscription.async_receive(yield), ouisync::NetworkEvent::peer_set_change);

        {
            auto p = a_session.get_peers(yield)[0];
            BOOST_REQUIRE_EQUAL(p.addr, b_addr);
            BOOST_REQUIRE(p.state.get_if<ouisync::PeerState::Active>() != nullptr);
        }

        a_session.remove_user_provided_peers({ b_addr }, yield);
        b_service.stop(yield);

        // Peer disconnected
        BOOST_REQUIRE_EQUAL(subscription.async_receive(yield), ouisync::NetworkEvent::peer_set_change);
        auto ps = a_session.get_peers(yield);
        BOOST_REQUIRE(ps.empty());

        a_service.stop(yield);
    }, check_exception);

    ctx.run();
}

BOOST_AUTO_TEST_CASE(repository_events) {
    asio::io_context ctx;
    TempDir tempdir;

    auto config_dir = mkdir(tempdir.path() / "config");
    auto store_dir = mkdir(tempdir.path() / "repos");

    asio::spawn(ctx, [&] (asio::yield_context yield) {
        ouisync::init_log();

        ouisync::Service service(yield.get_executor());
        service.start(config_dir, nullptr, yield);

        auto session = ouisync::Session::connect(config_dir, yield);
        session.set_store_dirs({ store_dir.string() }, yield);

        auto repo = session.create_repository(
            "sample-repo",
            std::nullopt, // read secret
            std::nullopt, // write secret
            std::nullopt, // token
            false,        // enable sync
            false,        // enable dht
            false,        // enable pex
            yield
        );

        auto subscription = repo.subscribe();

        repo.create_directory("etc", yield);

        subscription.async_receive(yield);

        BOOST_REQUIRE(true); // just to check we got here
    }, check_exception);

    ctx.run();
}

BOOST_AUTO_TEST_CASE(cancel_receive) {
    asio::io_context ctx;
    TempDir tempdir;

    auto config_dir = mkdir(tempdir.path() / "config");
    auto store_dir = mkdir(tempdir.path() / "repos");

    asio::spawn(ctx, [&] (asio::yield_context yield) {
        ouisync::init_log();

        ouisync::Service service(yield.get_executor());
        service.start(config_dir, nullptr, yield);

        auto session = ouisync::Session::connect(config_dir, yield);
        session.set_store_dirs({ store_dir.string() }, yield);

        auto repo = session.create_repository(
            "sample-repo",
            std::nullopt, // read secret
            std::nullopt, // write secret
            std::nullopt, // token
            false,        // enable sync
            false,        // enable dht
            false,        // enable pex
            yield
        );

        auto subscription = repo.subscribe();

        // Used to retrieve the result of the receive operation later.
        asio::experimental::channel<void(boost::system::error_code)> result(ctx, 1);

        asio::cancellation_signal cancellation_signal;

        // Nothing is happening in the repo so this should wait indefinitely.
        subscription.async_receive(
            asio::bind_cancellation_slot(
                cancellation_signal.slot(),
                [&](boost::system::error_code ec) {
                    result.try_send(ec);
                }
            )
        );

        cancellation_signal.emit(asio::cancellation_type::total);

        boost::system::error_code ec;
        result.async_receive(yield[ec]);
        BOOST_REQUIRE_EQUAL(ec, asio::error::operation_aborted);

        // The subscription is still usable after the cancellation.
        repo.create_directory("etc", yield);
        subscription.async_receive(yield);
    }, check_exception);

    ctx.run();
}

// Subscription requests are not awaited (the subscription is returned right away) and they may be
// sent only after other requests that are being written at the time, so they must not refer to the
// arguments passed to the api function, which may be gone (or changed) by then.
BOOST_AUTO_TEST_CASE(queued_subscription_arguments_are_not_borrowed) {
    asio::io_context ctx;
    TempDir tempdir;

    auto config_dir = mkdir(tempdir.path() / "config");

    asio::spawn(ctx, [&] (asio::yield_context yield) {
        ouisync::init_log();

        ouisync::Service service(yield.get_executor());
        service.start(config_dir, nullptr, yield);

        auto session = ouisync::Session::connect(config_dir, yield);

        // Start a request without waiting for it so that the subscription request below is queued.
        session.get_runtime_id(asio::detached);

        // Subscribe to the root state monitor (which always exists) and then immediately change
        // the path to a non-existing one. The service must see the original path.
        std::vector<ouisync::MonitorId> path;
        auto subscription = session.subscribe_to_state_monitor(path);
        path.push_back(ouisync::MonitorId { "does-not-exist", 0 });

        asio::experimental::channel<void(boost::system::error_code)> result(ctx, 1);
        asio::cancellation_signal cancellation_signal;

        subscription.async_receive(
            asio::bind_cancellation_slot(
                cancellation_signal.slot(),
                [&](boost::system::error_code ec) {
                    result.try_send(ec);
                }
            )
        );

        // A state monitor subscription emits the initial event immediately. If the service saw the
        // changed path, the subscription would fail instead. Time out in case nothing arrives at
        // all.
        asio::steady_timer timer(ctx, std::chrono::seconds(10));
        timer.async_wait([&](boost::system::error_code ec) {
            if (!ec) {
                cancellation_signal.emit(asio::cancellation_type::total);
            }
        });

        boost::system::error_code ec;
        result.async_receive(yield[ec]);
        timer.cancel();

        BOOST_REQUIRE_EQUAL(ec, boost::system::error_code());

        service.stop(yield);
    }, check_exception);

    ctx.run();
}
