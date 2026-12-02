// Two threads bump one counter without synchronization: TSan reports a data race.
#include <thread>

void bump(int* counter);

int main() {
    int counter = 0;
    std::thread first(bump, &counter);
    std::thread second(bump, &counter);
    first.join();
    second.join();
    return 0;
}
