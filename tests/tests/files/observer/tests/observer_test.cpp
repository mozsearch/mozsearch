// A test notifying observers of test-literal (in a test file, by its path
// kind), whose notifications diagrams of the topic leave out unless they
// include tests (see traverse's binding slots), with observer.cpp's
// stand-in for nsIObserverService.

namespace observer_test {

class Supports {};

class ObserverService {
 public:
  void NotifyObservers(Supports* aSubject, const char* aTopic,
                       const char16_t* aData);
};

void NotifyTestLiteralFromTest(ObserverService* aObs) {
  aObs->NotifyObservers(nullptr, "test-literal", nullptr);
}

}  // namespace observer_test
