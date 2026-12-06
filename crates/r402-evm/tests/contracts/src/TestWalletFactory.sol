// SPDX-License-Identifier: MIT
pragma solidity 0.8.24;

import {TestWallet} from "./TestWallet.sol";

contract TestWalletFactory {
    event Deployed(address indexed wallet, address indexed owner, bytes32 indexed salt);

    function deploy(address owner, bytes32 salt) external returns (address wallet) {
        wallet = address(new TestWallet{salt: salt}(owner));
        emit Deployed(wallet, owner, salt);
    }

    function predict(address owner, bytes32 salt) external view returns (address) {
        bytes32 hash = keccak256(
            abi.encodePacked(
                bytes1(0xff),
                address(this),
                salt,
                keccak256(abi.encodePacked(type(TestWallet).creationCode, abi.encode(owner)))
            )
        );
        return address(uint160(uint256(hash)));
    }
}
